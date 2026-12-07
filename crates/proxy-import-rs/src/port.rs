//! The Rust port of `proxy_import.py`.
//!
//! Top level holds only the bridged export; the typed Rust API is [`api`] (GLOSSARY:
//! `ProxyImport`). `fetch_proxy_list` is not bridged (rust-anything.json, `js_only`): it is
//! [`api::fetch_proxy_list`], proved by tests/api.rs against the original.

#![forbid(unsafe_code)]

pub mod api;

/// Port of `parse_proxy_list` (`proxy_import.py:135`).
///
/// `protocol` defaults to `"http"` in the source.
pub fn parse_proxy_list(text: String, protocol: String) -> Result<serde_json::Value, String> {
    let list = api::parse_proxy_list(&text, &protocol)
        .map_err(|error| format!("ProxyImportError: {error}"))?;
    let candidates: Vec<serde_json::Value> = list
        .candidates
        .iter()
        .map(|candidate| {
            let mut entry = serde_json::Map::new();
            entry.insert("host".into(), candidate.host.clone().into());
            entry.insert("port".into(), candidate.port.into());
            entry.insert("protocol".into(), candidate.protocol.as_str().into());
            if let Some(credentials) = &candidate.credentials {
                entry.insert("username".into(), credentials.username.clone().into());
                entry.insert("password".into(), credentials.password.clone().into());
            }
            entry.insert("_line".into(), candidate.line.into());
            serde_json::Value::Object(entry)
        })
        .collect();
    let errors: Vec<serde_json::Value> = list
        .errors
        .iter()
        .map(|error| serde_json::json!({"line": error.line, "error": error.error.0}))
        .collect();
    Ok(serde_json::json!({
        "candidates": candidates,
        "errors": errors,
        "duplicates": list.duplicates,
        "invalid": list.invalid(),
    }))
}
