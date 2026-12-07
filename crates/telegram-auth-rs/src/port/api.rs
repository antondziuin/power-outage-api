//! Telegram Mini App `initData` verification (`app/telegram_auth.py`), the Rust API.
//!
//! The server checks the HMAC-SHA256 signature Telegram computes with the bot token
//! (`secret = HMAC("WebAppData", token)`), the age of `auth_date`, and the `user` JSON, and
//! returns the verified user. Several bot tokens may be configured (production and staging).
//! The parsing reproduces CPython's `urllib.parse.parse_qsl(strict_parsing=True,
//! errors="strict", max_num_fields=32)` and `json.loads` with duplicate keys rejected.
//!
//! `init_data` is a `&str`. The original also refuses a `str` it cannot encode to UTF-8 (one
//! holding a lone surrogate) as [`TelegramAuthError::Data`] (since commit 2040c19); a caller that
//! decodes text which can hold one (a JSON string with an unpaired surrogate escape) must refuse
//! it the same way.

use hmac::{Hmac, Mac};
use py_json::{JsonError, Pairs, PyJson};
use serde::Serialize;
use sha2::Sha256;
use std::collections::BTreeMap;

/// The largest `initData` in UTF-8 bytes.
pub const MAX_INIT_DATA_BYTES: usize = 8192;
/// `parse_qsl(max_num_fields=32)`.
pub const MAX_FIELDS: usize = 32;
/// Default `max_age` and `future_skew` of `validate_init_data`, in seconds.
pub const MAX_AGE: i64 = 300;
pub const FUTURE_SKEW: i64 = 30;
/// Containers `json.loads` decodes when a `def` endpoint calls it. FastAPI runs such an endpoint
/// in one of anyio's worker threads (`run_in_threadpool`), where CPython 3.13 has four C
/// recursion levels fewer than module code ([`py_json::MAX_DEPTH`], 2998, what the recordings
/// call). The client login (`app/client_api.py` `login`) is one. Measured by
/// make_depth_fixtures.py (tests/fixtures/depth.json).
pub const WORKER_THREAD_JSON_DEPTH: usize = 2994;

/// Why `validate_init_data` refused the data. Every variant but `NotConfigured` is the original's
/// `TelegramAuthError` with that message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TelegramAuthError {
    /// `TelegramNotConfigured` (a subclass of `TelegramAuthError`): no bot token.
    NotConfigured,
    Data,
    Encoding,
    Fields,
    Signature,
    SignatureMismatch,
    NoAuthDate,
    Expired,
    User,
    Id,
    Profile,
}

impl TelegramAuthError {
    /// The Python exception class.
    pub fn class(self) -> &'static str {
        match self {
            Self::NotConfigured => "TelegramNotConfigured",
            _ => "TelegramAuthError",
        }
    }
}

impl std::fmt::Display for TelegramAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotConfigured => "Вхід через Telegram ще не налаштовано",
            Self::Data => "Некоректні дані Telegram",
            Self::Encoding => "Некоректне кодування Telegram",
            Self::Fields => "Некоректні поля Telegram",
            Self::Signature => "Некоректний підпис Telegram",
            Self::SignatureMismatch => "Підпис Telegram не збігається",
            Self::NoAuthDate => "Немає часу авторизації Telegram",
            Self::Expired => "Авторизація Telegram застаріла. Відкрийте застосунок знову",
            Self::User => "Некоректний користувач Telegram",
            Self::Id => "Некоректний ID Telegram",
            Self::Profile => "Некоректний профіль Telegram",
        })
    }
}

impl std::error::Error for TelegramAuthError {}

/// The verified user, serialized in the original's key order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TelegramUser {
    pub id: i64,
    pub first_name: String,
    pub last_name: String,
    pub username: String,
    pub language_code: String,
}

/// Python's `str.isspace()`, which is also `\s` of a `str` pattern: Rust's `char::is_whitespace`
/// plus the information separators U+001C..U+001F.
pub fn is_py_space(c: char) -> bool {
    py_text::is_space(c)
}

/// `parse_bot_tokens` over the text items of the original's argument (a `str` is one item; the
/// `str` items of a tuple or list in order; any other value has none): each item stripped and
/// split on `[,;\s]+`, empty parts dropped, duplicates dropped, first occurrence kept.
pub fn parse_bot_tokens<'a>(items: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for item in items {
        let parts = item
            .trim_matches(is_py_space)
            .split(|c| c == ',' || c == ';' || is_py_space(c));
        for part in parts {
            if !part.is_empty() && !seen.iter().any(|s| s == part) {
                seen.push(part.to_string());
            }
        }
    }
    seen
}

/// `primary_bot_token`: the first configured token, or `""`.
pub fn primary_bot_token<'a>(items: impl IntoIterator<Item = &'a str>) -> String {
    parse_bot_tokens(items).first().cloned().unwrap_or_default()
}

/// `unquote_plus(text, encoding="utf-8", errors="strict")`: `+` is a space; each run of ASCII
/// characters is percent-decoded to bytes and decoded as strict UTF-8, other text is kept
/// (`urllib.parse._generate_unquoted_parts`). `None` where CPython raises `UnicodeDecodeError`.
fn unquote_plus(text: &str) -> Option<String> {
    let text = text.replace('+', " ");
    if !text.contains('%') {
        return Some(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while !rest.is_empty() {
        let ascii = rest.find(|c: char| !c.is_ascii()).unwrap_or(rest.len());
        let (run, tail) = rest.split_at(ascii);
        out.push_str(&String::from_utf8(unquote_to_bytes(run)).ok()?);
        let other = tail.find(|c: char| c.is_ascii()).unwrap_or(tail.len());
        out.push_str(&tail[..other]);
        rest = &tail[other..];
    }
    Some(out)
}

/// `urllib.parse.unquote_to_bytes` of ASCII text: `%XX` with two hex digits is that byte, any
/// other `%` stays.
fn unquote_to_bytes(run: &str) -> Vec<u8> {
    let mut parts = run.split('%');
    let mut out = parts.next().unwrap_or_default().as_bytes().to_vec();
    for part in parts {
        let hex = part
            .get(..2)
            .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()));
        match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
            Some(byte) => out.extend([byte].iter().chain(&part.as_bytes()[2..])),
            None => out.extend(b"%".iter().chain(part.as_bytes())),
        }
    }
    out
}

/// `parse_qsl(text, keep_blank_values=True, strict_parsing=True, encoding="utf-8",
/// errors="strict", max_num_fields=32)`; `None` where it raises.
fn parse_qsl(text: &str) -> Option<Vec<(String, String)>> {
    if 1 + text.matches('&').count() > MAX_FIELDS {
        return None;
    }
    text.split('&')
        .map(|field| {
            let (name, value) = field.split_once('=')?;
            Some((unquote_plus(name)?, unquote_plus(value)?))
        })
        .collect()
}

/// `json.loads(text, object_pairs_hook=_unique_object)` and `_has_lone_surrogate` as the
/// original runs them (`telegram_auth.py:20-42`, `:123-128`): a repeated key in any object
/// raises `TelegramAuthError` inside the decoder, which the original's `except` turns into the
/// user error, like every JSON error and CPython's `RecursionError` (`json_depth` containers;
/// py_json counts two more levels to call the hook when an object closes and one for the
/// `parse_constant` of `NaN`, `Infinity` and `-Infinity`, tests/fixtures/depth.json). A lone
/// surrogate escape anywhere in the decoded value (keys too) is the same error; `py_json`
/// refuses it after reading the whole document, and every other failure gives the same
/// message, so the order does not show.
fn load_user(text: &str, json_depth: usize) -> Result<PyJson, TelegramAuthError> {
    let mut unique_object = |pairs: Pairs| {
        let mut result = BTreeMap::new();
        for (key, value) in pairs {
            if result.contains_key(&key) {
                return Err(JsonError {
                    class: "TelegramAuthError",
                    message: "Повторюване поле Telegram".into(),
                });
            }
            result.insert(key, value);
        }
        Ok(PyJson::Dict(result))
    };
    py_json::loads_with_pairs_hook_within(text, &mut unique_object, json_depth)
        .map_err(|_| TelegramAuthError::User)
}

fn hex_value(text: &str) -> Option<Vec<u8>> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

/// Whether `received` (64 hex digits, any case) is the signature of `check` with one of
/// `tokens`; constant-time like `hmac.compare_digest`.
fn signed_by_any(check: &[u8], received: &str, tokens: &[String]) -> bool {
    let Some(received) = hex_value(received) else {
        return false;
    };
    tokens.iter().any(|token| {
        let secret = mac(b"WebAppData", token.as_bytes()).map(|m| m.finalize().into_bytes());
        let mac = secret.and_then(|secret| mac(&secret, check));
        mac.is_some_and(|m| m.verify_slice(&received).is_ok())
    })
}

/// HMAC-SHA256 of `text` (HMAC takes a key of any length, so this is always `Some`).
fn mac(key: &[u8], text: &[u8]) -> Option<Hmac<Sha256>> {
    Some(Hmac::<Sha256>::new_from_slice(key).ok()?.chain_update(text))
}

/// `validate_init_data` with the freshness rule as a predicate over `int(auth_date)`, so callers
/// choose the clock and the number types (`validate_init_data` below is the original's default),
/// called from module code.
pub fn validate_init_data_with(
    init_data: &str,
    tokens: &[String],
    fresh: impl FnOnce(i64) -> bool,
) -> Result<TelegramUser, TelegramAuthError> {
    validate(init_data, tokens, fresh, py_json::MAX_DEPTH)
}

/// [`validate_init_data`] called where `json.loads` decodes at most `json_depth` containers:
/// [`WORKER_THREAD_JSON_DEPTH`] in a `def` endpoint.
pub fn validate_init_data_within(
    init_data: &str,
    tokens: &[String],
    now: f64,
    json_depth: usize,
) -> Result<TelegramUser, TelegramAuthError> {
    let fresh = |date: i64| {
        let age = now - date as f64;
        !(age > MAX_AGE as f64 || age < -(FUTURE_SKEW as f64))
    };
    validate(init_data, tokens, fresh, json_depth)
}

fn validate(
    init_data: &str,
    tokens: &[String],
    fresh: impl FnOnce(i64) -> bool,
    json_depth: usize,
) -> Result<TelegramUser, TelegramAuthError> {
    use TelegramAuthError as E;
    if tokens.is_empty() {
        return Err(E::NotConfigured);
    }
    if init_data.is_empty() || init_data.len() > MAX_INIT_DATA_BYTES {
        return Err(E::Data);
    }
    let bytes = init_data.as_bytes();
    let bad_escape = |(i, b): (usize, &u8)| {
        *b == b'%' && !(1..=2).all(|k| bytes.get(i + k).is_some_and(u8::is_ascii_hexdigit))
    };
    if bytes.iter().enumerate().any(bad_escape) {
        return Err(E::Encoding);
    }
    // Keys are ASCII, so their byte order is Python's `sorted` order.
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    for (key, value) in parse_qsl(init_data).ok_or(E::Data)? {
        let control = |c: char| (c as u32) < 32 || c as u32 == 127;
        if key.is_empty()
            || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || key.chars().chain(value.chars()).any(control)
            || fields.insert(key, value).is_some()
        {
            return Err(E::Fields);
        }
    }
    let received = fields.remove("hash").unwrap_or_default();
    if received.len() != 64 || !received.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(E::Signature);
    }
    let check: Vec<String> = fields.iter().map(|(k, v)| format!("{k}={v}")).collect();
    if !signed_by_any(check.join("\n").as_bytes(), &received, tokens) {
        return Err(E::SignatureMismatch);
    }
    let get = |name: &str| fields.get(name).map_or("", String::as_str);
    let date = get("auth_date");
    if date.is_empty() || date.len() > 12 || !date.bytes().all(|b| b.is_ascii_digit()) {
        return Err(E::NoAuthDate);
    }
    // At most 12 ASCII digits: always an i64.
    let date: i64 = date.parse().unwrap_or(i64::MAX);
    if !fresh(date) {
        return Err(E::Expired);
    }
    let Ok(user) = load_user(get("user"), json_depth)?.into_dict() else {
        return Err(E::Id);
    };
    let id: Option<i64> = match user.get("id") {
        Some(PyJson::Int(id)) => id.parse().ok(),
        _ => None,
    };
    let id = id.filter(|id| (1..1 << 52).contains(id)).ok_or(E::Id)?;
    // A profile field: a `str` of at most `maximum` code points, `""` when absent.
    let profile = |name: &str, maximum: usize| match user.get(name) {
        None => Ok(String::new()),
        Some(PyJson::Str(value)) if value.chars().count() <= maximum => Ok(value.clone()),
        Some(_) => Err(E::Profile),
    };
    Ok(TelegramUser {
        id,
        first_name: profile("first_name", 128)?,
        last_name: profile("last_name", 128)?,
        username: profile("username", 64)?,
        language_code: profile("language_code", 32)?,
    })
}

/// `validate_init_data(init_data, tokens, now=now)` with the default `max_age` (300 s) and
/// `future_skew` (30 s); `now` in Unix seconds (the original's `time.time()`); called from
/// module code.
pub fn validate_init_data(
    init_data: &str,
    tokens: &[String],
    now: f64,
) -> Result<TelegramUser, TelegramAuthError> {
    validate_init_data_within(init_data, tokens, now, py_json::MAX_DEPTH)
}
