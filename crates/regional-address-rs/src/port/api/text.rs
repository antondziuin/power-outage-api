//! Text rules of `regional_address.py`: `clean`, `gpv_code` and its regexes, `split_houses`,
//! `_iri_id`, `urllib.parse.unquote`, and the other regexes of the module, ported by hand with
//! CPython's `re` semantics on `str` patterns: `\d` is `str.isdecimal()`, `\s` `str.isspace()`,
//! `\w` `str.isalnum()` or `_`, and IGNORECASE compares simple lowercase forms plus
//! `re._casefix` (so `ſ` matches `s`, `ı` and `İ` match `i`, `ᲁ` matches `д`).

use py_formats::re_ci::ci_at;
use py_text::{is_decimal, is_space, is_word};
use py_value::PyValue;

/// Whether `lit` matches `s` at `i` exactly.
pub fn at(s: &[char], i: usize, lit: &[char]) -> bool {
    s.get(i..i + lit.len()) == Some(lit)
}

pub fn chars(text: &str) -> Vec<char> {
    text.chars().collect()
}

fn skip(s: &[char], mut i: usize, class: impl Fn(char) -> bool) -> usize {
    while i < s.len() && class(s[i]) {
        i += 1;
    }
    i
}

/// `str(value)`.
pub fn py_str(value: &PyValue) -> String {
    value.py_str()
}

/// `" ".join(text.split())`.
pub fn clean_text(text: &str) -> String {
    text.split(is_space)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// `clean(value)`: `""` for `None` (also for a missing value), else the words of `str(value)`.
pub fn clean(value: Option<&PyValue>) -> String {
    match value {
        None | Some(PyValue::Null) => String::new(),
        Some(PyValue::Str(s)) => clean_text(s),
        Some(v) => clean_text(&v.py_str()),
    }
}

fn one_nine(c: char) -> bool {
    matches!(c, '1'..='9')
}

/// `[1-9]\d?` at `i`: its end.
fn number_at(s: &[char], i: usize) -> Option<usize> {
    if !s.get(i).is_some_and(|&c| one_nine(c)) {
        return None;
    }
    Some(if s.get(i + 1).is_some_and(|&c| is_decimal(c)) {
        i + 2
    } else {
        i + 1
    })
}

fn text_of(s: &[char], from: usize, to: usize) -> String {
    s[from..to].iter().collect()
}

const CHERG: [char; 4] = ['ч', 'е', 'р', 'г'];
const PIDCHERG: [char; 7] = ['п', 'і', 'д', 'ч', 'е', 'р', 'г'];

/// `_QUEUE_WORDS.search(text)`:
/// `([1-9]\d?)\s*черг\w*\D{0,12}?([1-9]\d?)\s*підчерг`, IGNORECASE. A failed
/// `[1-9]\d?`, `\s*` or `черг` cannot be rescued by backtracking (a digit is neither a space nor a
/// letter); `\w*` (greedy) and `\D{0,12}?` (lazy) are tried in the engine's order.
fn queue_words(s: &[char]) -> Option<(String, String)> {
    for i in 0..s.len() {
        let Some(g1) = number_at(s, i) else { continue };
        let j = skip(s, g1, is_space);
        if !ci_at(s, j, &CHERG) {
            continue;
        }
        let w0 = j + CHERG.len();
        let wmax = skip(s, w0, is_word);
        for w in (w0..=wmax).rev() {
            for k in 0..=12 {
                let start = w + k;
                if start > s.len() || (k > 0 && is_decimal(s[start - 1])) {
                    break;
                }
                if let Some(g2) = number_at(s, start)
                    && ci_at(s, skip(s, g2, is_space), &PIDCHERG)
                {
                    return Some((text_of(s, i, g1), text_of(s, start, g2)));
                }
            }
        }
    }
    None
}

/// `_QUEUE.search(text)`: `(?<![\d.])([1-9]\d?)\s*\.\s*([1-9]\d?)(?!\d|\.\d)`. No backtracking
/// can rescue a failure here (a shorter group leaves a digit where a space, `.` or the
/// look-ahead's check stands).
fn queue_dots(s: &[char]) -> Option<(String, String)> {
    for i in 0..s.len() {
        if i > 0 && (is_decimal(s[i - 1]) || s[i - 1] == '.') {
            continue;
        }
        let Some(g1) = number_at(s, i) else { continue };
        let dot = skip(s, g1, is_space);
        if s.get(dot) != Some(&'.') {
            continue;
        }
        let j = skip(s, dot + 1, is_space);
        let Some(g2) = number_at(s, j) else { continue };
        let decimal = |k: usize| s.get(k).is_some_and(|&c| is_decimal(c));
        if decimal(g2) || (s.get(g2) == Some(&'.') && decimal(g2 + 1)) {
            continue;
        }
        return Some((text_of(s, i, g1), text_of(s, j, g2)));
    }
    None
}

/// `re.sub(r"\s*підчерг\w*", "", text, flags=re.IGNORECASE)`.
fn strip_subqueue_word(text: &str) -> String {
    let s = chars(text);
    let mut out = String::new();
    let mut i = 0;
    while i < s.len() {
        let j = skip(s.as_slice(), i, is_space);
        if ci_at(&s, j, &PIDCHERG) {
            i = skip(&s, j + PIDCHERG.len(), is_word);
            continue;
        }
        out.push(s[i]);
        i += 1;
    }
    out
}

/// `re.fullmatch(r"[1-9]\d?", text)`.
fn is_queue_number(text: &str) -> bool {
    let s = chars(text);
    number_at(&s, 0) == Some(s.len())
}

/// `_ROMAN.get(text, text)`.
fn roman(text: &str) -> String {
    match text {
        "І" | "I" => "1".into(),
        "ІІ" | "II" => "2".into(),
        "ІІІ" | "III" => "3".into(),
        other => other.into(),
    }
}

/// `gpv_code(queue, subqueue)` on the texts `clean()` gives for the two values (`subqueue`
/// `None` is Python's `None`): «4.2», «4 черга 2 підчерга» -> `GPV4.2`.
pub fn gpv_code(queue: &str, subqueue: Option<&str>) -> Option<String> {
    let first = clean_text(queue);
    if let Some(sub) = subqueue {
        let second = roman(py_text::strip(&strip_subqueue_word(&clean_text(sub))));
        return (is_queue_number(&first) && is_queue_number(&second))
            .then(|| format!("GPV{first}.{second}"));
    }
    let s = chars(&first);
    queue_words(&s)
        .or_else(|| queue_dots(&s))
        .map(|(a, b)| format!("GPV{a}.{b}"))
}

/// `gpv_code` of two Python values (`subqueue` `None` or missing: the one-argument form).
pub fn gpv_code_of(queue: Option<&PyValue>, subqueue: Option<&PyValue>) -> Option<String> {
    let sub = subqueue
        .filter(|v| !matches!(v, PyValue::Null))
        .map(|v| clean(Some(v)));
    gpv_code(&clean(queue), sub.as_deref())
}

/// `split_houses(value, separators)` on `str(value or "")` (`text`): `IndexError` for empty
/// separators.
pub fn split_houses(text: &str, separators: &str) -> Result<Vec<String>, crate::port::api::Error> {
    let seps = chars(separators);
    let Some(&first) = seps.first() else {
        return Err(crate::port::api::Error::new(
            "IndexError",
            "string index out of range",
        ));
    };
    let mut text = text.to_string();
    for sep in &seps[1..] {
        text = text.replace(*sep, first.encode_utf8(&mut [0; 4]));
    }
    Ok(text
        .split(first)
        .map(clean_text)
        .filter(|house| !house.is_empty())
        .collect())
}

/// `str(value or "")`.
pub fn or_empty(value: Option<&PyValue>) -> String {
    match value {
        Some(v) if v.truthy() => v.py_str(),
        _ => String::new(),
    }
}

/// `_iri_id(value)`: the numeric tail of an IRI (`"/api/pw_cities/12"`), also of a dict's `id`
/// (else `@id`).
pub fn iri_id(value: &PyValue) -> Option<String> {
    let value = match value {
        PyValue::Dict(map) => map.get("id").or_else(|| map.get("@id")),
        other => Some(other),
    };
    let text = or_empty(value);
    let text = text.trim_end_matches('/');
    let tail = text.rsplit('/').next().unwrap_or_default();
    (!tail.is_empty() && tail.chars().all(fetchers_rs::port::api::is_digit))
        .then(|| tail.to_string())
}

/// `urllib.parse.unquote(text)`: `%XX` runs decoded as UTF-8 with replacement.
pub fn unquote(text: &str) -> String {
    if !text.contains('%') {
        return text.to_string();
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let hex = |b: u8| char::from(b).to_digit(16);
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(Some(h)), Some(Some(l))) = (
                bytes.get(i + 1).map(|&b| hex(b)),
                bytes.get(i + 2).map(|&b| hex(b)),
            )
        {
            out.push(u8::try_from(h * 16 + l).unwrap_or(0));
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `re.search(r"знайдено записів:\s*0", page)`.
pub fn no_records(page: &str) -> bool {
    let s = chars(page);
    let lit = chars("знайдено записів:");
    (0..s.len()).any(|i| at(&s, i, &lit) && s.get(skip(&s, i + lit.len(), is_space)) == Some(&'0'))
}

/// `re.findall(r'href="([^"]+\.xlsx)"', page, re.I)`.
pub fn xlsx_links(page: &str) -> Vec<String> {
    let s = chars(page);
    let href = chars("href=\"");
    let ext = chars(".xlsx");
    let mut out = Vec::new();
    let mut i = 0;
    while i < s.len() {
        if ci_at(&s, i, &href) {
            let start = i + href.len();
            if let Some(quote) = s[start..].iter().position(|&c| c == '"').map(|q| start + q)
                && quote > start + ext.len()
                && ci_at(&s, quote - ext.len(), &ext)
            {
                out.push(text_of(&s, start, quote - ext.len() + ext.len()));
                i = quote + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// `re.findall(r"docs\.google\.com/spreadsheets/d/([A-Za-z0-9_-]{20,})", text)`.
pub fn sheet_ids(text: &str) -> Vec<String> {
    let s = chars(text);
    let lit = chars("docs.google.com/spreadsheets/d/");
    let id = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let mut out = Vec::new();
    let mut i = 0;
    while i < s.len() {
        if at(&s, i, &lit) {
            let start = i + lit.len();
            let end = skip(&s, start, id);
            if end - start >= 20 {
                out.push(text_of(&s, start, end));
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// `re.sub(r"\s*\((?:не)?побут[^)]*\)|[\s_]+(?:не)?побут\w*(?:\s+споживач\w*)?", "", title,
/// flags=re.I)`.
pub fn strip_consumer_kind(title: &str) -> String {
    let s = chars(title);
    let ne = chars("не");
    let pobut = chars("побут");
    let spozhyvach = chars("споживач");
    // `(?:не)?побут` at `i`: its end (with `не` first).
    let kind = |i: usize| -> Option<usize> {
        if ci_at(&s, i, &ne) && ci_at(&s, i + 2, &pobut) {
            return Some(i + 2 + pobut.len());
        }
        ci_at(&s, i, &pobut).then_some(i + pobut.len())
    };
    let first = |i: usize| -> Option<usize> {
        let j = skip(&s, i, is_space);
        if s.get(j) != Some(&'(') {
            return None;
        }
        let k = kind(j + 1)?;
        let close = s[k..].iter().position(|&c| c == ')')?;
        Some(k + close + 1)
    };
    let second = |i: usize| -> Option<usize> {
        let j = skip(&s, i, |c| is_space(c) || c == '_');
        if j == i {
            return None;
        }
        let k = skip(&s, kind(j)?, is_word);
        let m = skip(&s, k, is_space);
        if m > k && ci_at(&s, m, &spozhyvach) {
            return Some(skip(&s, m + spozhyvach.len(), is_word));
        }
        Some(k)
    };
    let mut out = String::new();
    let mut i = 0;
    while i < s.len() {
        if let Some(end) = first(i).or_else(|| second(i)) {
            i = end;
            continue;
        }
        out.push(s[i]);
        i += 1;
    }
    out
}

/// `re.fullmatch(r"xl/worksheets/sheet\d+\.xml", name)`.
pub fn is_sheet_name(name: &str) -> bool {
    name.strip_prefix("xl/worksheets/sheet")
        .and_then(|rest| rest.strip_suffix(".xml"))
        .is_some_and(|digits| !digits.is_empty() && digits.chars().all(is_decimal))
}

/// `re.search(r"громад|ТГ|РЕМ|район", otg)`.
pub fn names_community(otg: &str) -> bool {
    ["громад", "ТГ", "РЕМ", "район"]
        .iter()
        .any(|word| otg.contains(word))
}
