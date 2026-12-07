//! The harness exports of `src/port.rs` (not functions of the original): the Rust twins of
//! `record-env/sources_twin.py`, which call `Source(**fields)`, `public()`, `settings_for()`,
//! `BUILTIN_SOURCES` and `load_sources` in a folder holding the case's catalog files.

use super::api::{self, Source};
use super::{instance, load_sources, source_object};
use indexmap::IndexMap;
use py_value::PyValue;
use py_value::bridge::{from_bridge, to_bridge};
use serde_json::{Map, Value, json};

/// `PROJECT_ROOT` for `Settings.__post_init__` in `source_settings_for` (as rust/config-rs).
const CASE_PROJECT_ROOT: &str = config_rs::port::CASE_PROJECT_ROOT;

/// `source.<method>` on an argument that should be a `Source`.
fn source_arg(source: &Value, method: &str) -> Result<Source, String> {
    let attrs = instance(source, "Source").ok_or_else(|| {
        let type_name = py_args::type_name(source);
        format!("AttributeError: '{type_name}' object has no attribute '{method}'")
    })?;
    Source::new(fields(attrs)).map_err(|e| e.to_string())
}

/// Keyword arguments as Python values. A value a `PyValue` cannot hold (tuple, set, bytes) fails
/// every check of `Source` as an empty list does.
fn fields(map: &Map<String, Value>) -> IndexMap<String, PyValue> {
    map.iter()
        .map(|(k, v)| {
            (
                k.clone(),
                from_bridge(v).unwrap_or(PyValue::List(Vec::new())),
            )
        })
        .collect()
}

/// `load_sources(settings)` run in a new empty folder that holds `files`
/// (`{relative path: bytes}`) and is the working directory meanwhile (twin in
/// record-env/sources_twin.py).
pub fn load_sources_in(
    settings: serde_json::Value,
    files: serde_json::Value,
) -> Result<serde_json::Value, String> {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let folder = std::env::temp_dir().join(format!("sources-twin-{}-{n}", std::process::id()));
    let io = |e: std::io::Error| format!("RuntimeError: harness folder: {e}");
    let previous = std::env::current_dir().map_err(io)?;
    let run = || -> Result<Value, String> {
        std::fs::create_dir_all(&folder).map_err(io)?;
        let Some(files) = files
            .as_object()
            .filter(|_| matches!(py_args::PyArg::of(&files), py_args::PyArg::Dict(_)))
        else {
            let type_name = py_args::type_name(&files);
            return Err(format!(
                "AttributeError: '{type_name}' object has no attribute 'items'"
            ));
        };
        for (name, data) in files {
            let path = folder.join(name);
            std::fs::create_dir_all(path.parent().unwrap_or(&folder)).map_err(io)?;
            let Some(items) = data
                .get("$bytes")
                .and_then(Value::as_array)
                .filter(|_| py_args::type_name(data) == "bytes")
            else {
                let type_name = py_args::type_name(data);
                return Err(format!(
                    "TypeError: a bytes-like object is required, not '{type_name}'"
                ));
            };
            let bytes: Vec<u8> = items
                .iter()
                .filter_map(|b| u8::try_from(b.as_u64()?).ok())
                .collect();
            std::fs::write(path, bytes).map_err(io)?;
        }
        std::env::set_current_dir(&folder).map_err(io)?;
        load_sources(settings)
    };
    let result = run();
    let restored = std::env::set_current_dir(&previous).map_err(io);
    let _ = std::fs::remove_dir_all(&folder);
    restored.and(result)
}

/// `BUILTIN_SOURCES` (`sources.py:64`).
pub fn builtin_sources() -> Result<serde_json::Value, String> {
    Ok(json!({"$tuple": api::builtin_sources().iter().map(source_object).collect::<Vec<_>>()}))
}

/// `Source(**fields)` (`sources.py:17`).
pub fn source_new(fields: serde_json::Value) -> Result<serde_json::Value, String> {
    match (&fields, py_args::PyArg::of(&fields)) {
        (_, py_args::PyArg::Pairs(_)) => Err("TypeError: keywords must be strings".to_string()),
        (Value::Object(map), py_args::PyArg::Dict(_)) => Ok(source_object(
            &Source::new(self::fields(map)).map_err(|e| e.to_string())?,
        )),
        (_, arg) => Err(format!(
            "TypeError: app.sources.Source() argument after ** must be a mapping, not {}",
            arg.type_name()
        )),
    }
}

/// `source.public()` (`sources.py:52`).
pub fn source_public(source: serde_json::Value) -> Result<serde_json::Value, String> {
    Ok(to_bridge(&PyValue::Dict(
        source_arg(&source, "public")?.public(),
    )))
}

/// `source.settings_for(settings)` (`sources.py:55`).
pub fn source_settings_for(
    source: serde_json::Value,
    settings: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let source = source_arg(&source, "settings_for")?;
    let Some(attrs) = instance(&settings, "Settings") else {
        // The replace() arguments are evaluated first: `self.x or settings.x`.
        let missing = match (&source.poll_interval, &source.fetcher) {
            (None, _) => "poll_interval",
            (_, None) => "fetcher",
            _ => {
                return Err(
                    "TypeError: replace() should be called on dataclass instances".to_string(),
                );
            }
        };
        let type_name = py_args::type_name(&settings);
        return Err(format!(
            "AttributeError: '{type_name}' object has no attribute '{missing}'"
        ));
    };
    // The tuple field arrives as {"$tuple": [...]}; config-rs reads it as a list.
    let plain: Map<String, Value> = attrs
        .iter()
        .map(|(k, v)| {
            (
                k.clone(),
                v.get("$tuple").cloned().unwrap_or_else(|| v.clone()),
            )
        })
        .collect();
    let typed: config_rs::port::api::Settings = serde_json::from_value(Value::Object(plain))
        .map_err(|e| format!("TypeError: Settings the port cannot read: {e}"))?;
    let checked = source
        .settings_for(&typed, std::path::Path::new(CASE_PROJECT_ROOT))
        .map_err(|e| format!("ValueError: {e}"))?;
    // The result keeps the argument's Python values (an int interval stays an int); only the
    // replaced fields and what __post_init__ normalises change.
    let mut out = attrs.clone();
    out.insert("source_url".into(), Value::String(source.url.clone()));
    if let Some(interval) = &source.poll_interval {
        out.insert("poll_interval".into(), to_bridge(&interval.to_py()));
    }
    if let Some(fetcher) = &source.fetcher {
        out.insert("fetcher".into(), Value::String(fetcher.clone()));
    }
    for (name, value) in [
        ("proxy_host", &checked.proxy_host),
        ("proxy_type", &checked.proxy_type),
        ("admin_password", &checked.admin_password),
        ("admin_password_file", &checked.admin_password_file),
    ] {
        out.insert(name.into(), Value::String(value.clone()));
    }
    Ok(json!({"$object": "Settings", "attrs": out}))
}
