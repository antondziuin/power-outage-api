//! The Rust port of `operator_contacts.py`.
//!
//! The Rust API is [`api`]. The top-level function is the plain wrapper the Python binding in
//! `lib.rs` is generated from: every top-level `pub fn` here becomes a Python function, so typed
//! functions stay inside [`api`].
//!
//! The original takes an `app.sources.Source`. The bindings cannot carry a class instance: the
//! recorder stores it as `{"$object": "Source", "attrs": {..}}`, and the diff driver, which
//! cannot rebuild the class, passes that dict on as it is. The wrapper reads `id` and `url` from
//! it (support crate `py-args`, `attr`); any other argument raises the original's
//! `AttributeError` for `source.id`.

#![forbid(unsafe_code)]

pub mod api;

/// Port of `operator_contacts` (`operator_contacts.py:28`): the wrapper over
/// [`api::operator_contacts`] for a `Source` in the recorder's encoding.
pub fn operator_contacts(source: serde_json::Value) -> Result<serde_json::Value, String> {
    let id = py_args::attr(&source, "Source", "id")?;
    let url = py_args::attr(&source, "Source", "url")?;
    // Source.__post_init__ (app/sources.py:26) admits only `str` ids and URLs.
    let (Some(id), Some(url)) = (id.as_str(), url.as_str()) else {
        return Err("TypeError: Source.id and Source.url must be str".to_string());
    };
    let contacts = api::operator_contacts(id, url).map_err(|e| e.to_string())?;
    serde_json::to_value(contacts).map_err(|e| format!("TypeError: {e}"))
}
