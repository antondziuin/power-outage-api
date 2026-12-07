//! httpx 0.28 semantics that the provider clients of the original rely on, for the unit crates
//! that port them over their own HTTP traits (kd-client-rs, group-lookup-rs).
//!
//! Not a unit of the original: a support crate (rust/notes/unit-playbook.md, section 6). The
//! network itself (connections, TLS, proxies, redirects) is the HTTP layer's job and stays out;
//! this crate holds what httpx does to the bytes on either side of it:
//!
//! - [`Headers`]: `httpx.Headers` lookup (`get` joins repeated fields with `", "`) and the
//!   ascii / utf-8 / iso-8859-1 choice it makes for the whole header list.
//! - [`request_header_error`]: the `UnicodeEncodeError` of a request header that is not ASCII
//!   (`httpx.AsyncClient(headers=...)`), and [`ascii_encode_error`] (`str.encode("ascii")`).
//! - [`text`]: `Response.text` (the `charset` of `Content-Type` as `email.message` reads it, a
//!   codec lookup, `errors="replace"`); [`json`]: `Response.json()` (`json.loads(bytes)`).
//! - [`status_error`]: the `HTTPStatusError` text of `raise_for_status()`; [`reason_phrase`].
//! - [`urlencode`]: the query string `params=` gives (`urllib.parse.urlencode`, `quote_plus`).
//! - [`encode_json`]: the body of `json=` (`json.dumps(ensure_ascii=False,
//!   separators=(",", ":"), allow_nan=False)` in UTF-8).
//!
//! `tests/fixtures/cpython.json` (`python rust/py-httpx/make_fixtures.py`) holds what httpx
//! 0.28.1 on CPython 3.13 returns for each; `tests/httpx.rs` compares.

#![forbid(unsafe_code)]

use py_text::strip;
use py_value::{PyError, PyInt, PyValue};

/// `httpx.Headers` of a response: the raw fields in order, names as the server sent them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Headers {
    pub raw: Vec<(Vec<u8>, Vec<u8>)>,
}

/// The codec httpx decodes header bytes with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeaderCodec {
    Ascii,
    Utf8,
    Latin1,
}

impl Headers {
    /// Headers from text pairs (a test or a caller that already holds `str` fields).
    pub fn from_pairs<K: AsRef<str>, V: AsRef<str>>(pairs: &[(K, V)]) -> Self {
        let raw = pairs
            .iter()
            .map(|(k, v)| {
                (
                    k.as_ref().as_bytes().to_vec(),
                    v.as_ref().as_bytes().to_vec(),
                )
            })
            .collect();
        Headers { raw }
    }

    /// `Headers.encoding`: ascii when every name and value is ASCII, else utf-8 when every one
    /// decodes, else iso-8859-1.
    fn codec(&self) -> HeaderCodec {
        let all = |ok: fn(&[u8]) -> bool| self.raw.iter().all(|(k, v)| ok(k) && ok(v));
        if all(|b| b.is_ascii()) {
            HeaderCodec::Ascii
        } else if all(|b| std::str::from_utf8(b).is_ok()) {
            HeaderCodec::Utf8
        } else {
            HeaderCodec::Latin1
        }
    }

    /// `headers.get(name)`: every field named `name` (ASCII case-insensitive), decoded and
    /// joined with `", "`; `None` when there is none.
    pub fn get(&self, name: &str) -> Option<String> {
        let codec = self.codec();
        let wanted = name.to_ascii_lowercase();
        let found: Vec<String> = self
            .raw
            .iter()
            .filter(|(k, _)| k.to_ascii_lowercase() == wanted.as_bytes())
            .map(|(_, v)| match codec {
                HeaderCodec::Latin1 => v.iter().map(|&b| char::from(b)).collect(),
                // INFALLIBLE in effect: `codec` checked that every value decodes.
                _ => String::from_utf8_lossy(v).into_owned(),
            })
            .collect();
        (!found.is_empty()).then(|| found.join(", "))
    }

    /// `name in headers`.
    pub fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
    }
}

/// The message of the `UnicodeEncodeError` that `text.encode("ascii")` raises (CPython 3.13),
/// `None` when `text` is ASCII. The error spans the first run of non-ASCII characters, in
/// code points; a run of one names the character with an x, u or U escape (2, 4 or 8 hex digits).
pub fn ascii_encode_error(text: &str) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    let start = chars.iter().position(|c| !c.is_ascii())?;
    let end = start + chars[start..].iter().take_while(|c| !c.is_ascii()).count();
    let code = u32::from(chars[start]);
    let backslash = char::from(92u8);
    let what = match (end - start, code) {
        (1, 0..=0xff) => format!("character '{backslash}x{code:02x}' in position {start}"),
        (1, 0x100..=0xffff) => format!("character '{backslash}u{code:04x}' in position {start}"),
        (1, _) => format!("character '{backslash}U{code:08x}' in position {start}"),
        _ => format!("characters in position {start}-{}", end - 1),
    };
    Some(format!(
        "'ascii' codec can't encode {what}: ordinal not in range(128)"
    ))
}

/// `httpx.Headers(headers)` of `str` pairs, as `httpx.AsyncClient(headers=...)` builds it:
/// each name, then its value, is encoded as ASCII, pair by pair. The message of the first
/// `UnicodeEncodeError` (class `UnicodeEncodeError`, a `ValueError`), `None` when all encode.
pub fn request_header_error<K: AsRef<str>, V: AsRef<str>>(pairs: &[(K, V)]) -> Option<String> {
    pairs.iter().find_map(|(name, value)| {
        ascii_encode_error(name.as_ref()).or_else(|| ascii_encode_error(value.as_ref()))
    })
}

/// `codecs.lookup(name)` for the codecs [`text`] decodes: `encodings.normalize_encoding`, the
/// alias table, then the module name. `None` for any other name, known to Python or not.
fn codec_of(name: &str) -> Option<&'static str> {
    if !name.is_ascii() {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    let mut norm = String::new();
    let mut punct = false;
    for c in lower.chars() {
        if c.is_alphanumeric() || c == '.' {
            if punct && !norm.is_empty() {
                norm.push('_');
            }
            if c.is_ascii() {
                norm.push(c);
            }
            punct = false;
        } else {
            punct = true;
        }
    }
    #[rustfmt::skip]
    const ALIASES: [(&str, &str); 5] = [
        ("utf_8", "utf_8 cp65001 u8 utf utf8 utf8_ucs2 utf8_ucs4"),
        ("ascii", "ascii 646 ansi_x3.4_1968 ansi_x3.4_1986 ansi_x3_4_1968 cp367 csascii ibm367 iso646_us iso_646.irv_1991 iso_ir_6 us us_ascii"),
        ("latin_1", "latin_1 8859 cp819 csisolatin1 ibm819 iso8859 iso8859_1 iso_8859_1 iso_8859_1_1987 iso_ir_100 l1 latin latin1"),
        ("utf_8_sig", "utf_8_sig"),
        ("cp1251", "cp1251 1251 windows_1251"),
    ];
    let dotless = norm.replace('.', "_");
    ALIASES.iter().find_map(|(codec, names)| {
        names
            .split(' ')
            .any(|n| n == norm || n == dotless)
            .then_some(*codec)
    })
}

/// `email.message.Message.get_content_charset()` of a `Content-Type` value: the first plain
/// `charset` parameter, unquoted; else the RFC 2231 one (`charset*=`, `charset*0*=`, ... as
/// `email.utils.decode_params` joins and decodes them); ASCII only, lower-cased.
///
/// The `charset'lang'` prefix of an RFC 2231 value names the codec its text is decoded with;
/// codecs [`text`] does not decode are taken as unknown to Python (the text is kept), which
/// matches CPython for every ASCII-compatible codec except on text holding characters above
/// U+00FF. Not reproduced: a prefix holding NUL, or a continuation number over 4300 digits,
/// where CPython raises `ValueError`.
pub fn content_charset(content_type: &str) -> Option<String> {
    let params = parse_params(content_type);
    let (first, rest) = params.split_first()?;
    let is_charset = |k: &str| k.to_lowercase() == "charset";
    // RFC 2231 parameters by exact name (a bare attribute keeps its case), in first-seen order.
    let mut extended: Vec<(&str, Vec<Continuation>)> = Vec::new();
    let mut found = is_charset(&first.0).then(|| unquote(&first.1));
    for (name, value) in rest {
        match rfc2231_name(name) {
            Some((base, num)) => {
                let part = (num, unquote(value), name.ends_with('*'));
                match extended.iter_mut().find(|(n, _)| *n == base) {
                    Some((_, parts)) => parts.push(part),
                    None => extended.push((base, vec![part])),
                }
            }
            None if found.is_none() && is_charset(name) => found = Some(unquote(value)),
            None => {}
        }
    }
    let value = match found {
        Some(value) => value,
        None => {
            let (_, parts) = extended.into_iter().find(|(n, _)| is_charset(n))?;
            rfc2231_charset(parts)
        }
    };
    value.is_ascii().then(|| value.to_lowercase())
}

/// One RFC 2231 continuation: its number (no leading zeros), unquoted value, %-encoded.
type Continuation = (Option<String>, String, bool);

/// `email.utils.rfc2231_continuation` (`^(?P<name>\w+)\*((?P<num>[0-9]+)\*?)?$`): the name and
/// the continuation number without leading zeros (`""` for 0).
fn rfc2231_name(name: &str) -> Option<(&str, Option<String>)> {
    let (head, tail) = name.split_once('*')?;
    if head.is_empty() || !head.chars().all(py_text::is_word) {
        return None;
    }
    let digits = tail.strip_suffix('*').unwrap_or(tail);
    if tail.is_empty() {
        return Some((head, None));
    }
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((head, Some(digits.trim_start_matches('0').to_string())))
}

/// The charset `decode_params` and `get_content_charset` make of one RFC 2231 parameter's
/// continuations `(number, unquoted value, %-encoded)`.
fn rfc2231_charset(mut parts: Vec<Continuation>) -> String {
    if parts.iter().any(|(num, _, _)| num.as_deref() == Some("")) {
        parts.retain(|(num, _, _)| num.is_some());
    }
    let key = |num: &Option<String>| {
        let n = num.as_deref().unwrap_or("");
        (n.len(), n.to_string())
    };
    parts.sort_by_key(|(num, _, _)| key(num));
    let extended = parts.iter().any(|(_, _, encoded)| *encoded);
    let joined: String = parts
        .iter()
        .map(|(_, s, encoded)| {
            if *encoded {
                unquote_latin1(s)
            } else {
                s.clone()
            }
        })
        .collect();
    if !extended {
        return joined;
    }
    // `decode_rfc2231` splits the quoted text; only the third part is unquoted again.
    let quoted = joined.replace('\\', "\\\\").replace('"', "\\\"");
    let mut split = quoted.splitn(3, '\'');
    let (codec, text) = match (split.next(), split.next(), split.next()) {
        (Some(codec), Some(_), Some(text)) => (codec, unquote(&format!("\"{text}\""))),
        _ => ("", joined),
    };
    let codec = if codec.is_empty() { "us-ascii" } else { codec };
    let mut raw = Vec::new();
    for c in text.chars() {
        match u32::from(c) {
            n @ 0..=0xFF => raw.push(n as u8),
            n @ 0x100..=0xFFFF => raw.extend(format!("\\u{n:04x}").bytes()),
            n => raw.extend(format!("\\U{n:08x}").bytes()),
        }
    }
    codec_of(codec)
        .and_then(|codec| decode_strict(codec, &raw))
        .unwrap_or(text)
}

/// `urllib.parse.unquote(text, encoding="latin-1")`: `%XX` of ASCII hex digits to that byte.
fn unquote_latin1(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let hex = chars
            .get(i + 1..i + 3)
            .filter(|h| h.iter().all(char::is_ascii_hexdigit));
        match hex {
            Some(h) if chars[i] == '%' => {
                let byte = h
                    .iter()
                    .fold(0, |n, d| n * 16 + d.to_digit(16).unwrap_or(0));
                out.push(char::from_u32(byte).unwrap_or('\u{FFFD}'));
                i += 3;
            }
            _ => {
                out.push(chars[i]);
                i += 1;
            }
        }
    }
    out
}

/// `str(raw, codec)` (errors `strict`) for a codec [`codec_of`] names; `None` on a
/// `UnicodeDecodeError`.
fn decode_strict(codec: &str, raw: &[u8]) -> Option<String> {
    match codec {
        "latin_1" => Some(raw.iter().map(|&b| char::from(b)).collect()),
        "ascii" => raw.is_ascii().then(|| decode(codec, raw)),
        "cp1251" => (!raw.contains(&0x98)).then(|| decode(codec, raw)),
        "utf_8_sig" => {
            let body = raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(raw);
            String::from_utf8(body.to_vec()).ok()
        }
        _ => String::from_utf8(raw.to_vec()).ok(),
    }
}

/// Windows-1251, bytes 0x80..0xFF (`bytes(range(128, 256)).decode("cp1251", "replace")`).
#[rustfmt::skip]
const CP1251: [u16; 128] = [
    0x0402, 0x0403, 0x201A, 0x0453, 0x201E, 0x2026, 0x2020, 0x2021, 0x20AC, 0x2030, 0x0409, 0x2039, 0x040A, 0x040C, 0x040B, 0x040F,
    0x0452, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0xFFFD, 0x2122, 0x0459, 0x203A, 0x045A, 0x045C, 0x045B, 0x045F,
    0x00A0, 0x040E, 0x045E, 0x0408, 0x00A4, 0x0490, 0x00A6, 0x00A7, 0x0401, 0x00A9, 0x0404, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x0407,
    0x00B0, 0x00B1, 0x0406, 0x0456, 0x0491, 0x00B5, 0x00B6, 0x00B7, 0x0451, 0x2116, 0x0454, 0x00BB, 0x0458, 0x0405, 0x0455, 0x0457,
    0x0410, 0x0411, 0x0412, 0x0413, 0x0414, 0x0415, 0x0416, 0x0417, 0x0418, 0x0419, 0x041A, 0x041B, 0x041C, 0x041D, 0x041E, 0x041F,
    0x0420, 0x0421, 0x0422, 0x0423, 0x0424, 0x0425, 0x0426, 0x0427, 0x0428, 0x0429, 0x042A, 0x042B, 0x042C, 0x042D, 0x042E, 0x042F,
    0x0430, 0x0431, 0x0432, 0x0433, 0x0434, 0x0435, 0x0436, 0x0437, 0x0438, 0x0439, 0x043A, 0x043B, 0x043C, 0x043D, 0x043E, 0x043F,
    0x0440, 0x0441, 0x0442, 0x0443, 0x0444, 0x0445, 0x0446, 0x0447, 0x0448, 0x0449, 0x044A, 0x044B, 0x044C, 0x044D, 0x044E, 0x044F,
];

/// `raw.decode(codec, "replace")` for a codec [`codec_of`] names.
fn decode(codec: &str, content: &[u8]) -> String {
    let byte = |b: u8| -> char {
        match codec {
            "latin_1" => char::from(b),
            "cp1251" if b >= 0x80 => {
                char::from_u32(u32::from(CP1251[usize::from(b - 0x80)])).unwrap_or('\u{FFFD}')
            }
            _ if b.is_ascii() => char::from(b),
            _ => '\u{FFFD}',
        }
    };
    match codec {
        "latin_1" | "ascii" | "cp1251" => content.iter().map(|&b| byte(b)).collect(),
        "utf_8_sig" => {
            let body = content.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(content);
            String::from_utf8_lossy(body).into_owned()
        }
        _ => String::from_utf8_lossy(content).into_owned(),
    }
}

/// `email.message._parseparam` and the split of `_get_params_preserve`.
fn parse_params(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest_opt = Some(text);
    while let Some(rest) = rest_opt {
        let bytes = rest.as_bytes();
        let mut scan = 0usize;
        let mut quotes = 0usize;
        let mut end = None;
        while let Some(rel) = rest[scan..].find(';') {
            let e = scan + rel;
            for idx in scan..e {
                if bytes[idx] == b'"' && (idx == 0 || bytes[idx - 1] != b'\\') {
                    quotes += 1;
                }
            }
            scan = e + 1;
            if e == 0 || quotes.is_multiple_of(2) {
                end = Some(e);
                break;
            }
        }
        let field = match end {
            Some(e) => {
                rest_opt = Some(&rest[e + 1..]);
                &rest[..e]
            }
            None => {
                rest_opt = None;
                rest
            }
        };
        let param = match field.split_once('=') {
            Some((k, v)) => (strip(k).to_lowercase(), strip(v).to_string()),
            None => (strip(field).to_string(), String::new()),
        };
        out.push(param);
    }
    out
}

/// `email.utils.unquote`.
fn unquote(value: &str) -> String {
    if value.chars().count() > 1 {
        if value.starts_with('"') && value.ends_with('"') {
            let inner = &value[1..value.len() - 1];
            return inner.replace("\\\\", "\\").replace("\\\"", "\"");
        }
        if value.starts_with('<') && value.ends_with('>') {
            return value[1..value.len() - 1].to_string();
        }
    }
    value.to_string()
}

/// `Response.text`: the content decoded with the `charset` of `Content-Type` when Python knows
/// that codec, else UTF-8, with `errors="replace"`.
///
/// Decoded: utf-8 (and utf-8-sig), ascii, latin-1 and cp1251 under every alias Python accepts.
/// Another codec Python knows (utf-16, koi8-u, ...) is decoded as UTF-8 here: a limit of this
/// crate.
pub fn text(headers: &Headers, content: &[u8]) -> String {
    let codec = headers
        .get("Content-Type")
        .and_then(|ct| content_charset(&ct))
        .and_then(|cs| codec_of(&cs))
        .unwrap_or("utf_8");
    decode(codec, content)
}

/// `Response.json()`: `json.loads(content)` (encoding detection, `JSONDecodeError`,
/// `UnicodeDecodeError`, `RecursionError`).
pub fn json(content: &[u8]) -> Result<PyValue, PyError> {
    py_codecs::json::loads_bytes(content)
}

/// Whether `class` is a subclass of `ValueError` among the classes [`json`] raises.
pub fn is_value_error(class: &str) -> bool {
    matches!(
        class,
        "JSONDecodeError" | "UnicodeDecodeError" | "ValueError"
    )
}

/// `httpx.codes.get_reason_phrase(status)`: `""` for a code httpx does not name.
pub fn reason_phrase(status: i64) -> &'static str {
    #[rustfmt::skip]
    const CODES: [(i64, &str); 62] = [
        (100, "Continue"), (101, "Switching Protocols"), (102, "Processing"), (103, "Early Hints"),
        (200, "OK"), (201, "Created"), (202, "Accepted"), (203, "Non-Authoritative Information"),
        (204, "No Content"), (205, "Reset Content"), (206, "Partial Content"), (207, "Multi-Status"),
        (208, "Already Reported"), (226, "IM Used"), (300, "Multiple Choices"),
        (301, "Moved Permanently"), (302, "Found"), (303, "See Other"), (304, "Not Modified"),
        (305, "Use Proxy"), (307, "Temporary Redirect"), (308, "Permanent Redirect"),
        (400, "Bad Request"), (401, "Unauthorized"), (402, "Payment Required"), (403, "Forbidden"),
        (404, "Not Found"), (405, "Method Not Allowed"), (406, "Not Acceptable"),
        (407, "Proxy Authentication Required"), (408, "Request Timeout"), (409, "Conflict"),
        (410, "Gone"), (411, "Length Required"), (412, "Precondition Failed"),
        (413, "Request Entity Too Large"), (414, "Request-URI Too Long"),
        (415, "Unsupported Media Type"), (416, "Requested Range Not Satisfiable"),
        (417, "Expectation Failed"), (418, "I'm a teapot"), (421, "Misdirected Request"),
        (422, "Unprocessable Entity"), (423, "Locked"), (424, "Failed Dependency"),
        (425, "Too Early"), (426, "Upgrade Required"), (428, "Precondition Required"),
        (429, "Too Many Requests"), (431, "Request Header Fields Too Large"),
        (451, "Unavailable For Legal Reasons"), (500, "Internal Server Error"),
        (501, "Not Implemented"), (502, "Bad Gateway"), (503, "Service Unavailable"),
        (504, "Gateway Timeout"), (505, "HTTP Version Not Supported"),
        (506, "Variant Also Negotiates"), (507, "Insufficient Storage"), (508, "Loop Detected"),
        (510, "Not Extended"), (511, "Network Authentication Required"),
    ];
    CODES
        .iter()
        .find(|(code, _)| *code == status)
        .map_or("", |(_, phrase)| phrase)
}

/// `Response.reason_phrase`: the status line's phrase when the transport gave one (decoded as
/// ASCII, other bytes dropped), else [`reason_phrase`].
pub fn response_reason(status: i64, from_status_line: Option<&[u8]>) -> String {
    match from_status_line {
        Some(raw) => raw
            .iter()
            .filter(|b| b.is_ascii())
            .map(|&b| char::from(b))
            .collect(),
        None => reason_phrase(status).to_string(),
    }
}

/// `raise_for_status()`: `None` for a 2xx status, else the `HTTPStatusError` message. `reason`
/// is [`response_reason`], `url` the request URL as httpx shows it.
pub fn status_error(status: i64, reason: &str, url: &str, headers: &Headers) -> Option<String> {
    if (200..300).contains(&status) {
        return None;
    }
    let error_type = match status.div_euclid(100) {
        1 => "Informational response",
        3 => "Redirect response",
        4 => "Client error",
        5 => "Server error",
        _ => "Invalid status code",
    };
    let location = headers.get("location");
    let redirect = match location {
        Some(at) if [301, 302, 303, 307, 308].contains(&status) => {
            format!("Redirect location: '{at}'\n")
        }
        _ => String::new(),
    };
    Some(format!(
        "{error_type} '{status} {reason}' for url '{url}'\n{redirect}For more information check: https://developer.mozilla.org/en-US/docs/Web/HTTP/Status/{status}"
    ))
}

/// `urllib.parse.quote_plus(text)`: UTF-8 bytes, `A-Za-z0-9_.-~` kept, a space as `+`.
pub fn quote_plus(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for &b in text.as_bytes() {
        match b {
            b' ' => out.push('+'),
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(char::from(b));
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The query string of `params=` (`str(httpx.QueryParams(params))`): `key=value` pairs, both
/// [`quote_plus`]-encoded, joined with `&`. Values are already `primitive_value_to_str` text.
pub fn urlencode<K: AsRef<str>, V: AsRef<str>>(params: &[(K, V)]) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", quote_plus(k.as_ref()), quote_plus(v.as_ref())))
        .collect::<Vec<_>>()
        .join("&")
}

/// A URL without a query and its `params=`: `url?query`, as httpx sends it (the URL itself is
/// taken as already encoded; an empty `params` adds nothing).
pub fn with_params<K: AsRef<str>, V: AsRef<str>>(url: &str, params: &[(K, V)]) -> String {
    if params.is_empty() {
        url.to_string()
    } else {
        format!("{url}?{}", urlencode(params))
    }
}

/// The request body of `json=`: `json.dumps(value, ensure_ascii=False, separators=(",", ":"),
/// allow_nan=False).encode("utf-8")`. NaN and infinities are `ValueError`, as there.
pub fn encode_json(value: &PyValue) -> Result<Vec<u8>, PyError> {
    let mut out = String::new();
    write_json(value, &mut out)?;
    Ok(out.into_bytes())
}

enum JsonPiece<'a> {
    Value(&'a PyValue),
    Key(&'a str, bool),
    Comma,
    Close(char),
}

fn write_json(root: &PyValue, out: &mut String) -> Result<(), PyError> {
    let mut todo = vec![JsonPiece::Value(root)];
    while let Some(piece) = todo.pop() {
        match piece {
            JsonPiece::Key(key, first) => {
                if !first {
                    out.push(',');
                }
                json_str(key, out);
                out.push(':');
            }
            JsonPiece::Comma => out.push(','),
            JsonPiece::Close(c) => out.push(c),
            JsonPiece::Value(value) => match value {
                PyValue::Null => out.push_str("null"),
                PyValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
                PyValue::Int(PyInt::Small(i)) => out.push_str(&i.to_string()),
                PyValue::Int(PyInt::Big(text)) => out.push_str(text),
                PyValue::Float(x) if !x.is_finite() => {
                    return Err(PyError::new(
                        "ValueError",
                        format!(
                            "Out of range float values are not JSON compliant: {}",
                            py_value::float_str(*x)
                        ),
                    ));
                }
                PyValue::Float(x) => out.push_str(&py_json::float_repr(*x)),
                PyValue::Str(s) => json_str(s, out),
                PyValue::List(items) => {
                    out.push('[');
                    todo.push(JsonPiece::Close(']'));
                    for (i, item) in items.iter().enumerate().rev() {
                        todo.push(JsonPiece::Value(item));
                        if i > 0 {
                            todo.push(JsonPiece::Comma);
                        }
                    }
                }
                PyValue::Dict(map) => {
                    out.push('{');
                    todo.push(JsonPiece::Close('}'));
                    for (i, (key, item)) in map.iter().enumerate().rev() {
                        todo.push(JsonPiece::Value(item));
                        todo.push(JsonPiece::Key(key, i == 0));
                    }
                }
            },
        }
    }
    Ok(())
}

/// A `str` as `json.dumps(..., ensure_ascii=False)` writes it.
pub fn json_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}
