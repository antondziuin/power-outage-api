//! `Request.cookies` of Starlette 1.0.0: `cookie_parser` (`starlette/requests.py`) over every
//! `Cookie` field, and `http.cookies._unquote` of CPython 3.13 for the values.

use indexmap::IndexMap;

/// `http.cookies._unquote(value)`: a value of two or more characters in double quotes loses
/// them, and inside, `\ooo` (`[0-3][0-7][0-7]`) becomes that character and `\` before any
/// other character but a newline becomes that character (`re.sub(r'\\(?:([0-3][0-7][0-7])|(.))')`).
pub fn unquote(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() < 2 || chars[0] != '"' || chars[chars.len() - 1] != '"' {
        return value.to_string();
    }
    let inner = &chars[1..chars.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut at = 0;
    while at < inner.len() {
        let c = inner[at];
        if c == '\\' {
            let octal = inner.get(at + 1..at + 4).filter(|d| {
                ('0'..='3').contains(&d[0])
                    && ('0'..='7').contains(&d[1])
                    && ('0'..='7').contains(&d[2])
            });
            if let Some(digits) = octal {
                let code = digits
                    .iter()
                    .fold(0, |n, d| n * 8 + d.to_digit(8).unwrap_or(0));
                out.extend(char::from_u32(code));
                at += 4;
                continue;
            }
            if let Some(&next) = inner.get(at + 1).filter(|&&next| next != '\n') {
                out.push(next);
                at += 2;
                continue;
            }
        }
        out.push(c);
        at += 1;
    }
    out
}

/// `cookie_parser(cookie_string)`: chunks split on `;`, each on its first `=` (none: an empty
/// name), name and value stripped as `str.strip()` strips; a chunk with both empty is skipped;
/// a repeated name keeps its first place and its last value.
pub fn cookie_parser(cookie_string: &str) -> IndexMap<String, String> {
    let mut cookies = IndexMap::new();
    parse_into(&mut cookies, cookie_string);
    cookies
}

fn parse_into(cookies: &mut IndexMap<String, String>, cookie_string: &str) {
    for chunk in cookie_string.split(';') {
        let (key, value) = chunk.split_once('=').unwrap_or(("", chunk));
        let (key, value) = (py_text::strip(key), py_text::strip(value));
        if !key.is_empty() || !value.is_empty() {
            cookies.insert(key.to_string(), unquote(value));
        }
    }
}

/// `Request.cookies`: every `Cookie` field (latin-1 text) parsed in order into one dict.
pub fn request_cookies<'a>(fields: impl IntoIterator<Item = &'a str>) -> IndexMap<String, String> {
    let mut cookies = IndexMap::new();
    for field in fields {
        parse_into(&mut cookies, field);
    }
    cookies
}
