//! The Rust port of `kd_captcha.py`.
//!
//! The Rust API is [`api`]. The top-level function is the plain wrapper the Python binding in
//! `lib.rs` is generated from: every top-level `pub fn` here becomes a Python function, so typed
//! functions stay inside [`api`]. It takes the argument as the bindings pass a Python object
//! (a JSON value), because the original accepts any object and gives `""` for one that is not a
//! `str`.

#![forbid(unsafe_code)]

pub mod api;

/// Port of `site_key` (`kd_captcha.py:38`): `""` unless `link` is a `str` naming an official
/// Kyiv Digital challenge page; then `KD_RECAPTCHA_SITE_KEY` when it has the sitekey shape, the
/// built-in key otherwise.
pub fn site_key(link: serde_json::Value) -> Result<String, String> {
    Ok(match link {
        serde_json::Value::String(link) => api::site_key_from_env(Some(&link)),
        _ => String::new(),
    })
}
