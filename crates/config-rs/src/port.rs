//! The Rust port of `app/config.py`, bridged through `original/config_env.py`.
//!
//! The original exports only the `Settings` dataclass, which reads the process environment.
//! `config_env.settings_from_env(env)` is the data-only seam the bridge carries: `Settings()`
//! built from an explicit map, returned as a dict of its fields. The typed API that rust/app and
//! later units use is [`api`] (`Settings::from_vars`); the top level holds only the binding.

#![forbid(unsafe_code)]

pub mod api;

use std::path::Path;

use py_text::PyInt;

/// `CASE_PROJECT_ROOT` of `original/config_env.py`: the `PROJECT_ROOT` of the bridged cases.
pub const CASE_PROJECT_ROOT: &str = if cfg!(windows) {
    r"C:\project"
} else {
    "/project"
};

/// The int fields without an upper bound, which can hold a value beyond `i64`.
const UNBOUNDED_INTS: [(&str, &str, i64); 3] = [
    ("browser_retries", "DTEK_BROWSER_RETRIES", 3),
    ("backup_keep", "POWER_BACKUP_KEEP", 14),
    ("public_rate_limit", "POWER_PUBLIC_RATE_LIMIT", 120),
];

/// Port of `settings_from_env` (`original/config_env.py`): `Settings()` from `env`, as a dict.
pub fn settings_from_env(
    env: std::collections::HashMap<String, String>,
) -> Result<serde_json::Value, String> {
    let settings = api::Settings::from_vars(&env, Path::new(CASE_PROJECT_ROOT))
        .map_err(|error| format!("ValueError: {error}"))?;
    let mut fields =
        serde_json::to_value(&settings).map_err(|error| format!("RuntimeError: {error}"))?;
    for (field, name, default) in UNBOUNDED_INTS {
        if let Ok(PyInt::Big(text)) = api::env_int(&env, name, default) {
            fields[field] = serde_json::json!({ "$int": text });
        }
    }
    Ok(fields)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::settings_from_env;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    fn error(pairs: &[(&str, &str)]) -> String {
        settings_from_env(env(pairs)).err().unwrap_or_default()
    }

    #[test]
    fn ints_beyond_i64_pass_through_exactly() {
        let nines = "9".repeat(25);
        let fields =
            settings_from_env(env(&[("DTEK_BROWSER_RETRIES", &nines)])).unwrap_or_default();
        assert_eq!(
            fields["browser_retries"],
            serde_json::json!({ "$int": nines })
        );
        let negative = format!("-{nines}");
        assert!(error(&[("DTEK_BROWSER_RETRIES", &negative)]).ends_with(&negative));
    }

    #[test]
    fn a_set_proxy_variable_wins_even_when_empty() {
        assert_eq!(
            error(&[("PROXY_ENABLED", ""), ("POWER_PROXY_ENABLED", "1")]),
            "ValueError: PROXY_ENABLED має бути 0 або 1"
        );
        let fields = settings_from_env(env(&[("PROXY_PORT", " "), ("POWER_PROXY_PORT", "x")]))
            .unwrap_or_default();
        assert_eq!(fields["proxy_port"], 1086);
    }

    #[test]
    fn python_whitespace_and_case_rules() {
        // U+212A KELVIN SIGN lowercases to an ASCII `k`, so the host is valid.
        let fields = settings_from_env(env(&[("POWER_MCP_HOST", "\u{212a}YIV.example")]))
            .unwrap_or_default();
        assert_eq!(fields["mcp_host"], "kyiv.example");
        // `\x1c` is whitespace for str.strip() but not around a number for float().
        let fields = settings_from_env(env(&[("DTEK_POLL_INTERVAL", "\x1c")])).unwrap_or_default();
        assert_eq!(fields["poll_interval"], 60.0);
        assert!(error(&[("DTEK_POLL_INTERVAL", "\x1c5")]).contains("'\\x1c5'"));
    }

    #[test]
    fn the_first_bad_field_in_dataclass_order_is_reported() {
        let message = error(&[("POWER_MQTT_PORT", "x"), ("DTEK_POLL_INTERVAL", "y")]);
        assert!(
            message.starts_with("ValueError: DTEK_POLL_INTERVAL"),
            "{message}"
        );
    }
}
