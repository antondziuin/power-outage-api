//! The Rust port of `sources.py`.
//!
//! The Rust API is [`api`] (GLOSSARY: `Source`, `SourceId`). The top-level functions are the plain
//! wrappers the Python bindings in `lib.rs` are generated from (every top-level `pub fn` here
//! becomes a Python function). A dataclass instance crosses them as the recorder encodes it,
//! `{"$object": "Source" | "Settings", "attrs": {...}}` (rust/py-args explains why), and comes
//! back the same way.
//!
//! The `Source` class stays in Python (`rust-anything.json`, `js_only`). Its behaviour is bridged
//! through harness exports that are not functions of the original: `source_new` (`Source(**fields)`),
//! `source_public`, `source_settings_for` and `builtin_sources` (`BUILTIN_SOURCES`), plus
//! `load_sources_in` (`load_sources` in a folder holding the case's catalog file). Their bodies
//! are in `harness/exports.rs`; their Python twins are in `record-env/sources_twin.py`, which
//! `record-env/sitecustomize.py` adds to `app.sources` only while rust/harness/record_unit.ps1
//! records this crate.

#![forbid(unsafe_code)]

pub mod api;

// The harness exports' bodies are test scaffolding, like tests/: they live outside src/ so that
// src/ holds only the port (rust/notes/unit-playbook.md, section 3a).
#[path = "../harness/exports.rs"]
mod harness;

use api::Source;
use py_value::PyValue;
use py_value::bridge::to_bridge;
use serde_json::{Map, Value, json};

/// The attributes of a dataclass instance of `class`, as the bindings pass it.
fn instance<'a>(value: &'a Value, class: &str) -> Option<&'a Map<String, Value>> {
    let object = value
        .as_object()
        .filter(|o| o.len() == 2 && o.get("$object").is_some_and(|c| c == class))?;
    object.get("attrs")?.as_object()
}

fn source_object(source: &Source) -> Value {
    json!({"$object": "Source", "attrs": to_bridge(&PyValue::Dict(source.public()))})
}

/// A `str` attribute of the `Settings` argument.
fn setting<'a>(settings: &'a Value, name: &str) -> Result<&'a str, String> {
    py_args::attr(settings, "Settings", name)?
        .as_str()
        .ok_or_else(|| {
            format!("TypeError: Settings.{name} other than a str is not supported by the port")
        })
}

/// Port of `load_sources` (`sources.py:96`).
pub fn load_sources(settings: serde_json::Value) -> Result<serde_json::Value, String> {
    let sources_file = setting(&settings, "sources_file")?;
    let (source_url, default_source) = (
        setting(&settings, "source_url")?,
        setting(&settings, "default_source")?,
    );
    let catalog =
        api::load_catalog(sources_file, source_url, default_source).map_err(|e| e.to_string())?;
    Ok(Value::Object(
        catalog
            .iter()
            .map(|(id, source)| (id.clone(), source_object(source)))
            .collect(),
    ))
}

/// Harness export: `load_sources(settings)` run in a new empty folder that holds `files`
/// (`{relative path: bytes}`) and is the working directory meanwhile (twin in
/// record-env/sources_twin.py).
pub fn load_sources_in(
    settings: serde_json::Value,
    files: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::load_sources_in(settings, files)
}

/// Harness export: `BUILTIN_SOURCES` (`sources.py:64`).
pub fn builtin_sources() -> Result<serde_json::Value, String> {
    harness::builtin_sources()
}

/// Harness export: `Source(**fields)` (`sources.py:17`).
pub fn source_new(fields: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::source_new(fields)
}

/// Harness export: `source.public()` (`sources.py:52`).
pub fn source_public(source: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::source_public(source)
}

/// Harness export: `source.settings_for(settings)` (`sources.py:55`).
pub fn source_settings_for(
    source: serde_json::Value,
    settings: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::source_settings_for(source, settings)
}
