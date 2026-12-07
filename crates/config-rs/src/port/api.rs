//! Typed Rust API of `app/config.py`: the GLOSSARY's `Settings` (module `config`).
//!
//! `Settings::from_vars` is `Settings()` built from an explicit map of variables instead of the
//! process environment; `Settings::validated` is its `__post_init__`, for settings changed in code
//! (`dataclasses.replace`). Field order, defaults, parse rules and error messages are the
//! original's (ADR-016). The original's `isinstance` checks guard against values of the wrong
//! Python type passed in code; the Rust types rule those out, so they have no counterpart here.
//!
//! Ints are `i64`. Python ints have no bound: a value outside `i64` is clamped, which keeps every
//! range check's answer (all bounds are small), and [`env_int`] gives the exact value.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::hash::BuildHasher;
use std::path::Path;

use py_text::{PyInt, parse_float, parse_int, repr, strip};

/// `MIN_ADMIN_PASSWORD_LENGTH`.
pub const MIN_ADMIN_PASSWORD_LENGTH: usize = 8;

/// The names `logging.getLevelName` maps to a level when app/config.py is imported.
const LOG_LEVELS: [&str; 8] = [
    "CRITICAL", "FATAL", "ERROR", "WARN", "WARNING", "INFO", "DEBUG", "NOTSET",
];

/// Where `Settings` reads its variables: what `os.getenv(name)` returns.
pub trait Vars {
    fn var(&self, name: &str) -> Option<&str>;
}

impl<S: BuildHasher> Vars for HashMap<String, String, S> {
    fn var(&self, name: &str) -> Option<&str> {
        self.get(name).map(String::as_str)
    }
}

impl Vars for BTreeMap<String, String> {
    fn var(&self, name: &str) -> Option<&str> {
        self.get(name).map(String::as_str)
    }
}

/// The process environment as `os.environ` sees it: on Windows the names are upper-cased (the
/// last of two names that differ only in case wins). Values that are not UTF-8 are converted
/// lossily.
pub fn process_vars() -> HashMap<String, String> {
    std::env::vars_os()
        .map(|(name, value)| {
            let name = name.to_string_lossy();
            let name = if cfg!(windows) {
                name.to_uppercase()
            } else {
                name.into_owned()
            };
            (name, value.to_string_lossy().into_owned())
        })
        .collect()
}

/// The `ValueError` that `Settings()` raises.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

fn fail<T>(message: impl Into<String>) -> Result<T, ConfigError> {
    Err(ConfigError(message.into()))
}

/// `_env_int(name, default)`: unset or blank gives the default, else Python's `int(raw)`.
pub fn env_int(
    vars: &(impl Vars + ?Sized),
    name: &str,
    default: i64,
) -> Result<PyInt, ConfigError> {
    match vars.var(name) {
        Some(raw) if !strip(raw).is_empty() => parse_int(raw)
            .map_err(|_| ConfigError(format!("{name} очікує ціле число, отримано: {}", repr(raw)))),
        _ => Ok(PyInt::Small(default)),
    }
}

/// `_env_float(name, default)`: unset or blank gives the default, else Python's `float(raw)`.
pub fn env_float(
    vars: &(impl Vars + ?Sized),
    name: &str,
    default: f64,
) -> Result<f64, ConfigError> {
    match vars.var(name) {
        Some(raw) if !strip(raw).is_empty() => parse_float(raw)
            .map_err(|_| ConfigError(format!("{name} очікує число, отримано: {}", repr(raw)))),
        _ => Ok(default),
    }
}

/// `_env_bool(name, default)`: exactly `0` or `1`; set and empty is an error.
pub fn env_bool(
    vars: &(impl Vars + ?Sized),
    name: &str,
    default: bool,
) -> Result<bool, ConfigError> {
    match vars.var(name) {
        None => Ok(default),
        Some("1") => Ok(true),
        Some("0") => Ok(false),
        Some(_) => fail(format!("{name} має бути 0 або 1")),
    }
}

struct Reader<'a, V: Vars + ?Sized>(&'a V);

impl<V: Vars + ?Sized> Reader<'_, V> {
    /// `os.getenv(name, default)`.
    fn text(&self, name: &str, default: &str) -> String {
        self.0.var(name).unwrap_or(default).to_string()
    }

    fn stripped(&self, name: &str, default: &str) -> String {
        strip(self.0.var(name).unwrap_or(default)).to_string()
    }

    /// `os.getenv(name, default) == "1"` (the lenient legacy flags).
    fn lenient(&self, name: &str, default: &str) -> bool {
        self.0.var(name).unwrap_or(default) == "1"
    }

    fn int(&self, name: &str, default: i64) -> Result<i64, ConfigError> {
        env_int(self.0, name, default).map(|value| value.saturating_i64())
    }

    fn float(&self, name: &str, default: f64) -> Result<f64, ConfigError> {
        env_float(self.0, name, default)
    }

    fn flag(&self, name: &str, default: bool) -> Result<bool, ConfigError> {
        env_bool(self.0, name, default)
    }

    /// `"PROXY_X" if os.getenv("PROXY_X") is not None else "POWER_PROXY_X"`.
    fn proxy_name<'n>(&self, name: &'n str, legacy: &'n str) -> &'n str {
        if self.0.var(name).is_some() {
            name
        } else {
            legacy
        }
    }

    fn proxy_text(&self, name: &str, legacy: &str, default: &str) -> String {
        match self.0.var(name) {
            Some(value) => value.to_string(),
            None => self.text(legacy, default),
        }
    }
}

fn under_root(project_root: &Path, parts: &[&str]) -> String {
    let mut path = project_root.to_path_buf();
    path.extend(parts);
    path.to_string_lossy().into_owned()
}

/// `app.config.Settings`. Field order is the original's (also the order of `serde` output).
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Settings {
    pub sources_file: String,
    pub default_source: String,
    pub browser_state_dir: String,
    pub address_poll_interval: f64,
    pub address_refresh_interval: f64,
    pub address_min_delay: f64,
    pub address_cache_ttl: f64,
    pub street_sweep_enabled: bool,
    pub address_subscriptions_only: bool,
    pub street_sweep_min_delay: f64,
    pub street_sweep_default_delay: f64,
    pub street_sweep_startup_delay: f64,
    pub regional_catalog_interval: f64,
    pub source_url: String,
    pub db_path: String,
    pub mcp_host: String,
    pub poll_interval: f64,
    pub request_timeout: f64,
    pub schedule_fallback_enabled: bool,
    pub schedule_fallback_max_age_seconds: f64,
    pub schedule_primary_timeout_seconds: f64,
    pub group_lookup_enabled: bool,
    pub group_lookup_cache_ttl_seconds: i64,
    pub group_lookup_retry_seconds: i64,
    pub user_agent: String,
    pub fetcher: String,
    pub browser_timeout: f64,
    pub browser_retries: i64,
    pub browser_concurrency: i64,
    pub browser_images: bool,
    pub browser_park_idle: bool,
    pub browser_address_idle_seconds: f64,
    pub poll_timeout: f64,
    pub retry_backoff_max: f64,
    pub store_raw_html: bool,
    pub log_level: String,
    pub log_file: String,
    pub shared_problems_file: String,
    pub backup_dir: String,
    pub backup_interval_hours: f64,
    pub backup_keep: i64,
    pub backup_compress: bool,
    pub backup_gzip_level: i64,
    pub poll_on_startup: bool,
    pub kd_enabled: bool,
    pub kd_db_path: String,
    pub kd_base_url: String,
    pub kd_push_webhook: String,
    pub kd_ca_bundle: String,
    pub kd_cert_sha1: String,
    pub yasno_enabled: bool,
    pub yasno_db_path: String,
    pub yasno_push_webhook: String,
    pub yasno_cert_sha1: String,
    pub yasno_client_id: String,
    pub yasno_authority: String,
    pub yasno_auth_redirect_uri: String,
    pub yasno_app_redirect_uri: String,
    pub yasno_scope: String,
    pub yasno_api_base_url: String,
    pub yasno_android_release: String,
    pub yasno_android_sdk: String,
    pub yasno_android_id: String,
    pub yasno_android_device: String,
    pub yasno_goog_api_key: String,
    pub yasno_ca_bundle: String,
    /// Secret (`repr=False`).
    pub admin_password: String,
    pub admin_password_file: String,
    /// Secret (`repr=False`).
    pub api_token: String,
    pub public_rate_limit: i64,
    pub public_cache_ttl: f64,
    pub integration_event_retention_days: i64,
    pub integration_state_max_age_seconds: f64,
    pub integration_journal_codec: String,
    pub integration_grouped_journal_sources: Vec<String>,
    /// Secret (`repr=False`).
    pub telegram_bot_token: String,
    pub telegram_bot_username: String,
    pub mqtt_host: String,
    pub mqtt_port: i64,
    pub mqtt_username: String,
    /// Secret (`repr=False`).
    pub mqtt_password: String,
    pub mqtt_ca_file: String,
    pub mqtt_topic_prefix: String,
    pub mqtt_scan_interval: f64,
    pub provider_proxy_required: bool,
    pub proxy_enabled: bool,
    pub proxy_host: String,
    pub proxy_port: i64,
    pub proxy_type: String,
    pub proxy_connect_timeout: f64,
    /// Secret (`repr=False`).
    pub proxy_username: String,
    /// Secret (`repr=False`).
    pub proxy_password: String,
    pub proxy_read_timeout: f64,
    pub proxy_write_timeout: f64,
    pub proxy_healthcheck_url: String,
}

/// The fields the original leaves out of `repr` (`field(repr=False)`).
const SECRETS: [&str; 6] = [
    "admin_password",
    "api_token",
    "telegram_bot_token",
    "mqtt_password",
    "proxy_username",
    "proxy_password",
];

impl fmt::Debug for Settings {
    /// Like the dataclass `repr`: every field but the secrets.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = f.debug_struct("Settings");
        if let Ok(serde_json::Value::Object(fields)) = serde_json::to_value(self) {
            for (name, value) in fields
                .iter()
                .filter(|(name, _)| !SECRETS.contains(&name.as_str()))
            {
                out.field(name, value);
            }
        }
        out.finish()
    }
}

impl Settings {
    /// `Settings()` with `os.getenv` reading `vars`. `project_root` is `PROJECT_ROOT` (the parent
    /// of app/), under which the KD, YASNO and admin password files default.
    pub fn from_vars(
        vars: &(impl Vars + ?Sized),
        project_root: &Path,
    ) -> Result<Settings, ConfigError> {
        let r = Reader(vars);
        // Fields are read in the original's order, so the first bad variable is the one reported.
        let settings = Settings {
            sources_file: r.text("POWER_SOURCES_FILE", ""),
            default_source: r.text("POWER_DEFAULT_SOURCE", "dtek-kyiv"),
            browser_state_dir: r.text("POWER_BROWSER_STATE_DIR", "data/browser"),
            address_poll_interval: r.float("POWER_ADDRESS_POLL_INTERVAL", 60.0)?,
            address_refresh_interval: r.float("POWER_ADDRESS_REFRESH_INTERVAL", 300.0)?,
            address_min_delay: r.float("POWER_ADDRESS_MIN_DELAY", 0.5)?,
            address_cache_ttl: r.float("POWER_ADDRESS_CACHE_TTL", 60.0)?,
            street_sweep_enabled: r.flag("POWER_STREET_SWEEP_ENABLED", true)?,
            address_subscriptions_only: r.flag("POWER_ADDRESS_SUBSCRIPTIONS_ONLY", false)?,
            street_sweep_min_delay: r.float("POWER_STREET_SWEEP_MIN_DELAY", 2.0)?,
            street_sweep_default_delay: r.float("POWER_STREET_SWEEP_DEFAULT_DELAY", 10.0)?,
            street_sweep_startup_delay: r.float("POWER_STREET_SWEEP_STARTUP_DELAY", 60.0)?,
            regional_catalog_interval: r.float("POWER_REGIONAL_CATALOG_INTERVAL", 86400.0)?,
            source_url: r.text(
                "DTEK_SOURCE_URL",
                "https://www.dtek-kem.com.ua/ua/shutdowns",
            ),
            db_path: r.text("DTEK_DB_PATH", "data/dtek.db"),
            mcp_host: r
                .stripped("POWER_MCP_HOST", "mcp.example.invalid")
                .to_lowercase(),
            poll_interval: r.float("DTEK_POLL_INTERVAL", 60.0)?,
            request_timeout: r.float("DTEK_REQUEST_TIMEOUT", 30.0)?,
            schedule_fallback_enabled: r.flag("POWER_SCHEDULE_FALLBACK_ENABLED", true)?,
            schedule_fallback_max_age_seconds: r
                .float("POWER_SCHEDULE_FALLBACK_MAX_AGE_SECONDS", 86400.0)?,
            schedule_primary_timeout_seconds: r
                .float("POWER_SCHEDULE_PRIMARY_TIMEOUT_SECONDS", 60.0)?,
            group_lookup_enabled: r.flag("POWER_GROUP_LOOKUP_ENABLED", true)?,
            group_lookup_cache_ttl_seconds: r
                .int("POWER_GROUP_LOOKUP_CACHE_TTL_SECONDS", 604800)?,
            group_lookup_retry_seconds: r.int("POWER_GROUP_LOOKUP_RETRY_SECONDS", 900)?,
            user_agent: r.text("DTEK_USER_AGENT", ""),
            fetcher: r.text("DTEK_FETCHER", "auto"),
            browser_timeout: r.float("DTEK_BROWSER_TIMEOUT", 45.0)?,
            browser_retries: r.int("DTEK_BROWSER_RETRIES", 3)?,
            browser_concurrency: r.int("POWER_BROWSER_CONCURRENCY", 0)?,
            browser_images: r.flag("POWER_BROWSER_IMAGES", false)?,
            browser_park_idle: r.flag("POWER_BROWSER_PARK_IDLE", true)?,
            browser_address_idle_seconds: r.float("POWER_BROWSER_ADDRESS_IDLE_SECONDS", 120.0)?,
            poll_timeout: r.float("DTEK_POLL_TIMEOUT", 600.0)?,
            retry_backoff_max: r.float("DTEK_RETRY_BACKOFF_MAX", 300.0)?,
            store_raw_html: r.lenient("DTEK_STORE_RAW_HTML", "0"),
            log_level: r.text("POWER_LOG_LEVEL", "INFO"),
            log_file: r.text("POWER_LOG_FILE", "data/logs/service.log"),
            shared_problems_file: r.text("POWER_SHARED_PROBLEMS_FILE", ""),
            backup_dir: r.text("POWER_BACKUP_DIR", "data/backups"),
            backup_interval_hours: r.float("POWER_BACKUP_INTERVAL_HOURS", 24.0)?,
            backup_keep: r.int("POWER_BACKUP_KEEP", 14)?,
            backup_compress: r.flag("POWER_BACKUP_COMPRESS", true)?,
            backup_gzip_level: r.int("POWER_BACKUP_GZIP_LEVEL", 1)?,
            poll_on_startup: r.lenient("DTEK_POLL_ON_STARTUP", "1"),
            kd_enabled: r.lenient("KD_ENABLED", "1"),
            kd_db_path: r.text("KD_DB_PATH", &under_root(project_root, &["data", "kd.db"])),
            kd_base_url: r.text("KD_BASE_URL", "https://kyiv.digital"),
            kd_push_webhook: r.text("KD_PUSH_WEBHOOK", ""),
            kd_ca_bundle: r.text("KD_CA_BUNDLE", "certs/kyiv-digital-anchors.pem"),
            kd_cert_sha1: r.text("KD_CERT_SHA1", ""),
            yasno_enabled: r.lenient("YASNO_ENABLED", "0"),
            yasno_db_path: r.text(
                "YASNO_DB_PATH",
                &under_root(project_root, &["data", "yasno.db"]),
            ),
            yasno_push_webhook: r.text("YASNO_PUSH_WEBHOOK", ""),
            yasno_cert_sha1: r.text(
                "YASNO_CERT_SHA1",
                "470fa2b4ae81cd56ecbcda9735803434cec591fa",
            ),
            yasno_client_id: r.text("YASNO_CLIENT_ID", "0ce1809d-fd6a-40e5-9341-4222d06c00a3"),
            yasno_authority: r.text(
                "YASNO_AUTHORITY",
                "https://login.yasno.ua/0a7343d9-a7fb-4915-a143-b4b671f48aa5/B2C_1A_SIGNUP_SIGNIN",
            ),
            yasno_auth_redirect_uri: r.text("YASNO_AUTH_REDIRECT_URI", ""),
            yasno_app_redirect_uri: r.text(
                "YASNO_APP_REDIRECT_URI",
                "msauth://com.dsolutions.yasnomobile/xb2DQCaO6b6UjOKP726qSV%2F7YLw%3D",
            ),
            yasno_scope: r.text("YASNO_SCOPE", "BackendAPI/user_access"),
            yasno_api_base_url: r.text("YASNO_API_BASE_URL", "https://app.yasno.ua/api"),
            yasno_android_release: r.text("YASNO_ANDROID_RELEASE", "14"),
            yasno_android_sdk: r.text("YASNO_ANDROID_SDK", "34"),
            yasno_android_id: r.text("YASNO_ANDROID_ID", ""),
            yasno_android_device: r.text("YASNO_ANDROID_DEVICE", "Samsung SM-S911N"),
            yasno_goog_api_key: r.text(
                "YASNO_GOOG_API_KEY",
                "",
            ),
            yasno_ca_bundle: r.text("YASNO_CA_BUNDLE", ""),
            admin_password: r.text("POWER_ADMIN_PASSWORD", ""),
            admin_password_file: r.text(
                "POWER_ADMIN_PASSWORD_FILE",
                &under_root(project_root, &["data", "admin_password"]),
            ),
            api_token: r.text("POWER_API_TOKEN", ""),
            public_rate_limit: r.int("POWER_PUBLIC_RATE_LIMIT", 120)?,
            public_cache_ttl: r.float("POWER_PUBLIC_CACHE_TTL", 5.0)?,
            integration_event_retention_days: r
                .int("POWER_INTEGRATION_EVENT_RETENTION_DAYS", 30)?,
            integration_state_max_age_seconds: r
                .float("POWER_INTEGRATION_STATE_MAX_AGE_SECONDS", 600.0)?,
            integration_journal_codec: match r.stripped("POWER_INTEGRATION_JOURNAL_CODEC", "") {
                codec if codec.is_empty() => "zdict".to_string(),
                codec => codec.to_lowercase(),
            },
            integration_grouped_journal_sources: unique_list(
                &r.text("POWER_INTEGRATION_GROUPED_JOURNAL_SOURCES", ""),
            ),
            telegram_bot_token: r.stripped("TELEGRAM_BOT_TOKEN", ""),
            telegram_bot_username: r
                .stripped("TELEGRAM_BOT_USERNAME", "example_power_bot")
                .trim_start_matches('@')
                .to_string(),
            mqtt_host: r.stripped("POWER_MQTT_HOST", ""),
            mqtt_port: r.int("POWER_MQTT_PORT", 8883)?,
            mqtt_username: r.stripped("POWER_MQTT_USERNAME", ""),
            mqtt_password: r.text("POWER_MQTT_PASSWORD", ""),
            mqtt_ca_file: r.stripped("POWER_MQTT_CA_FILE", ""),
            mqtt_topic_prefix: r.stripped("POWER_MQTT_TOPIC_PREFIX", "dtek-data"),
            mqtt_scan_interval: r.float("POWER_MQTT_SCAN_INTERVAL", 5.0)?,
            provider_proxy_required: r.flag("POWER_PROVIDER_PROXY_REQUIRED", false)?,
            proxy_enabled: r.flag(r.proxy_name("PROXY_ENABLED", "POWER_PROXY_ENABLED"), true)?,
            proxy_host: strip(&r.proxy_text("PROXY_HOST", "POWER_PROXY_HOST", "192.168.0.2"))
                .to_string(),
            proxy_port: r.int(r.proxy_name("PROXY_PORT", "POWER_PROXY_PORT"), 1086)?,
            proxy_type: strip(&r.proxy_text("PROXY_TYPE", "POWER_PROXY_TYPE", "socks5h"))
                .to_lowercase(),
            proxy_connect_timeout: r.float(
                r.proxy_name("PROXY_CONNECT_TIMEOUT", "POWER_PROXY_CONNECT_TIMEOUT"),
                15.0,
            )?,
            proxy_username: r.proxy_text("PROXY_USERNAME", "POWER_PROXY_USERNAME", ""),
            proxy_password: r.proxy_text("PROXY_PASSWORD", "POWER_PROXY_PASSWORD", ""),
            proxy_read_timeout: r.float(
                r.proxy_name("PROXY_READ_TIMEOUT", "POWER_PROXY_READ_TIMEOUT"),
                60.0,
            )?,
            proxy_write_timeout: r.float(
                r.proxy_name("PROXY_WRITE_TIMEOUT", "POWER_PROXY_WRITE_TIMEOUT"),
                60.0,
            )?,
            proxy_healthcheck_url: strip(&r.proxy_text(
                "PROXY_HEALTHCHECK_URL",
                "POWER_PROXY_HEALTHCHECK_URL",
                "https://api.ipify.org",
            ))
            .to_string(),
        };
        let exact_retries = env_int(vars, "DTEK_BROWSER_RETRIES", 3)?;
        settings.check(project_root, &exact_retries.to_string())
    }

    /// `__post_init__` for settings built or changed in code (`dataclasses.replace`): the same
    /// checks and normalisation as [`Settings::from_vars`].
    pub fn validated(self, project_root: &Path) -> Result<Settings, ConfigError> {
        let retries = self.browser_retries.to_string();
        self.check(project_root, &retries)
    }

    /// `__post_init__`, in the original's order. `retries_repr` is `repr(browser_retries)`.
    fn check(mut self, project_root: &Path, retries_repr: &str) -> Result<Settings, ConfigError> {
        if !self.mcp_host.is_empty() && !is_dns_name(&self.mcp_host) {
            return fail("POWER_MCP_HOST має бути DNS-ім'ям без схеми, порту або шляху");
        }
        if !(3600..=2592000).contains(&self.group_lookup_cache_ttl_seconds) {
            return fail("POWER_GROUP_LOOKUP_CACHE_TTL_SECONDS має бути від 3600 до 2592000");
        }
        if !(120..=86400).contains(&self.group_lookup_retry_seconds) {
            return fail("POWER_GROUP_LOOKUP_RETRY_SECONDS має бути від 120 до 86400");
        }
        if !(60.0..=86400.0).contains(&self.schedule_fallback_max_age_seconds) {
            return fail("POWER_SCHEDULE_FALLBACK_MAX_AGE_SECONDS має бути від 60 до 86400");
        }
        if !(1..=3650).contains(&self.integration_event_retention_days) {
            return fail("POWER_INTEGRATION_EVENT_RETENTION_DAYS має бути від 1 до 3650");
        }
        if !at_least(self.integration_state_max_age_seconds, 60.0) {
            return fail("POWER_INTEGRATION_STATE_MAX_AGE_SECONDS має бути щонайменше 60 секунд");
        }
        if !["text", "zlib", "zdict"].contains(&self.integration_journal_codec.as_str()) {
            return fail("POWER_INTEGRATION_JOURNAL_CODEC має бути text, zlib або zdict");
        }
        if !self
            .integration_grouped_journal_sources
            .iter()
            .all(|source| is_source_id(source))
        {
            return fail(
                "POWER_INTEGRATION_GROUPED_JOURNAL_SOURCES має містити ID джерел через кому",
            );
        }

        let username = &self.telegram_bot_username;
        if !(5..=32).contains(&username.len()) || !username.bytes().all(is_word_byte) {
            return fail("TELEGRAM_BOT_USERNAME має бути ім'ям бота без URL");
        }
        if !(1..=65535).contains(&self.mqtt_port) {
            return fail("POWER_MQTT_PORT має бути від 1 до 65535");
        }
        if !at_least(self.mqtt_scan_interval, 1.0) {
            return fail("POWER_MQTT_SCAN_INTERVAL має бути щонайменше 1 секунду");
        }
        let topic_segment =
            |s: &str| !s.is_empty() && s.bytes().all(|b| is_word_byte(b) || b == b'-');
        if !self.mqtt_topic_prefix.split('/').all(topic_segment) {
            return fail("POWER_MQTT_TOPIC_PREFIX містить недопустимі символи");
        }
        if !self.mqtt_host.is_empty() && has_space_or(&self.mqtt_host, &['/', '\\', '\0']) {
            return fail("POWER_MQTT_HOST має бути ім'ям хоста або IP без URL");
        }

        self.proxy_host = strip(&self.proxy_host).to_string();
        if self.proxy_enabled && self.proxy_host.is_empty() {
            return fail("PROXY_HOST не може бути порожнім");
        }
        if !self.proxy_host.is_empty() && has_space_or(&self.proxy_host, &['/', '\\', '@', '\0']) {
            return fail("PROXY_HOST має бути ім'ям хоста або IP без URL");
        }
        if !(1..=65535).contains(&self.proxy_port) {
            return fail("PROXY_PORT має бути від 1 до 65535");
        }
        let proxy_type = match strip(&self.proxy_type).to_lowercase().as_str() {
            "socks5" => "socks5h".to_string(),
            "socks4a" => "socks4".to_string(),
            "https" => "http".to_string(),
            other => other.to_string(),
        };
        if !["socks5h", "socks4", "http", "auto"].contains(&proxy_type.as_str()) {
            return fail("PROXY_TYPE має бути socks5h, socks4, http або auto");
        }
        self.proxy_type = proxy_type;
        if self.provider_proxy_required && (!self.proxy_enabled || self.proxy_type != "http") {
            return fail(
                "POWER_PROVIDER_PROXY_REQUIRED потребує PROXY_ENABLED=1 і PROXY_TYPE=http",
            );
        }
        for credential in [&self.proxy_username, &self.proxy_password] {
            if credential
                .chars()
                .any(|c| u32::from(c) < 32 || u32::from(c) == 127)
            {
                return fail(
                    "Параметри авторизації проксі мають бути рядками без керівних символів",
                );
            }
            if credential.len() > 255 {
                return fail("Параметри авторизації проксі мають бути не довші 255 байтів");
            }
        }
        if !self.proxy_password.is_empty() && self.proxy_username.is_empty() {
            return fail("Пароль проксі потребує імені користувача");
        }
        if self.proxy_type == "socks4" && !self.proxy_password.is_empty() {
            return fail("SOCKS4 підтримує лише USERID, без пароля");
        }
        if !self.proxy_username.is_empty()
            && self.proxy_password.is_empty()
            && ["socks5h", "auto"].contains(&self.proxy_type.as_str())
        {
            return fail("Авторизація SOCKS5 потребує імені користувача та пароля");
        }
        for (name, value) in [
            ("proxy_connect_timeout", self.proxy_connect_timeout),
            ("proxy_read_timeout", self.proxy_read_timeout),
            ("proxy_write_timeout", self.proxy_write_timeout),
        ] {
            if !positive(value) {
                return fail(format!("{name} має бути скінченним додатним числом"));
            }
        }
        if !is_http_url(&self.proxy_healthcheck_url) {
            return fail("PROXY_HEALTHCHECK_URL має починатися з http:// або https://");
        }

        for (name, value) in [
            ("address_poll_interval", self.address_poll_interval),
            ("address_cache_ttl", self.address_cache_ttl),
            ("address_min_delay", self.address_min_delay),
        ] {
            if !positive(value) {
                return fail(format!("{name} має бути скінченним додатним числом"));
            }
        }
        if !at_least(self.address_refresh_interval, 0.0) {
            return fail("address_refresh_interval має бути скінченним невід'ємним числом");
        }
        if !LOG_LEVELS.contains(&self.log_level.to_uppercase().as_str()) {
            return fail(format!(
                "POWER_LOG_LEVEL: невідомий рівень {}",
                repr(&self.log_level)
            ));
        }
        if !at_least(self.backup_interval_hours, 0.0) {
            return fail("backup_interval_hours має бути скінченним невід'ємним числом");
        }
        if self.backup_keep < 1 {
            return fail("backup_keep має бути щонайменше 1");
        }
        if !(1..=9).contains(&self.backup_gzip_level) {
            return fail("POWER_BACKUP_GZIP_LEVEL має бути від 1 до 9");
        }
        if self.public_rate_limit < 1 {
            return fail("POWER_PUBLIC_RATE_LIMIT має бути щонайменше 1");
        }
        if !at_least(self.public_cache_ttl, 0.0) {
            return fail("POWER_PUBLIC_CACHE_TTL має бути скінченним невід'ємним числом");
        }
        if self.address_min_delay < 0.5 {
            return fail("Пауза між адресними запитами має бути щонайменше 0,5 секунди");
        }
        if self.address_subscriptions_only && self.street_sweep_enabled {
            return fail("POWER_ADDRESS_SUBSCRIPTIONS_ONLY requires POWER_STREET_SWEEP_ENABLED=0");
        }
        for (name, value) in [
            ("street_sweep_min_delay", self.street_sweep_min_delay),
            (
                "street_sweep_default_delay",
                self.street_sweep_default_delay,
            ),
            (
                "street_sweep_startup_delay",
                self.street_sweep_startup_delay,
            ),
        ] {
            if !value.is_finite() {
                return fail(format!("{name} має бути скінченним числом"));
            }
        }
        if !(0.5..=600.0).contains(&self.street_sweep_min_delay) {
            return fail("POWER_STREET_SWEEP_MIN_DELAY має бути від 0,5 до 600 секунд");
        }
        if !(self.street_sweep_min_delay..=600.0).contains(&self.street_sweep_default_delay) {
            return fail(
                "POWER_STREET_SWEEP_DEFAULT_DELAY має бути не меншим за POWER_STREET_SWEEP_MIN_DELAY і не більшим за 600 секунд",
            );
        }
        if self.street_sweep_startup_delay < 0.0 {
            return fail("POWER_STREET_SWEEP_STARTUP_DELAY має бути невід'ємним");
        }
        if !at_least(self.regional_catalog_interval, 0.0) {
            return fail("POWER_REGIONAL_CATALOG_INTERVAL має бути скінченним невід'ємним числом");
        }
        for (name, value) in [
            ("poll_interval", self.poll_interval),
            ("request_timeout", self.request_timeout),
            ("browser_timeout", self.browser_timeout),
            ("retry_backoff_max", self.retry_backoff_max),
            ("poll_timeout", self.poll_timeout),
        ] {
            if !positive(value) {
                return fail(format!(
                    "{name} має бути скінченним додатним числом, отримано: {}",
                    float_repr(value)
                ));
            }
        }
        if !positive(self.schedule_primary_timeout_seconds) {
            return fail(
                "POWER_SCHEDULE_PRIMARY_TIMEOUT_SECONDS має бути додатним скінченним числом",
            );
        }
        if !(0..=64).contains(&self.browser_concurrency) {
            return fail("POWER_BROWSER_CONCURRENCY має бути від 0 до 64");
        }
        if !at_least(self.browser_address_idle_seconds, 0.0) {
            return fail(
                "POWER_BROWSER_ADDRESS_IDLE_SECONDS має бути скінченним невід'ємним числом",
            );
        }
        if self.browser_retries < 1 {
            return fail(format!(
                "browser_retries має бути >= 1, отримано: {retries_repr}"
            ));
        }
        if !is_http_url(&self.kd_base_url) {
            return fail("KD_BASE_URL має починатися з http:// або https://");
        }
        if !self.yasno_api_base_url.is_empty() && !is_http_url(&self.yasno_api_base_url) {
            return fail("YASNO_API_BASE_URL має починатися з http:// або https://");
        }
        if !self.yasno_authority.is_empty() && !is_http_url(&self.yasno_authority) {
            return fail("YASNO_AUTHORITY має починатися з http:// або https://");
        }
        self.admin_password = strip(&self.admin_password).to_string();
        if !self.admin_password.is_empty()
            && self.admin_password.chars().count() < MIN_ADMIN_PASSWORD_LENGTH
        {
            return fail(format!(
                "POWER_ADMIN_PASSWORD має містити щонайменше {MIN_ADMIN_PASSWORD_LENGTH} символів"
            ));
        }
        if strip(&self.admin_password_file).is_empty() {
            self.admin_password_file = under_root(project_root, &["data", "admin_password"]);
        }
        let token = strip(&self.api_token);
        if !token.is_empty() && token.chars().count() < 16 {
            return fail("POWER_API_TOKEN має містити щонайменше 16 символів");
        }
        Ok(self)
    }
}

/// `tuple(dict.fromkeys(s.strip() for s in raw.split(",") if s.strip()))`.
fn unique_list(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in raw.split(',').map(strip).filter(|item| !item.is_empty()) {
        if !out.iter().any(|seen| seen == item) {
            out.push(item.to_string());
        }
    }
    out
}

/// `math.isfinite(value) and value > 0`.
fn positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

/// `math.isfinite(value) and value >= minimum`.
fn at_least(value: f64, minimum: f64) -> bool {
    value.is_finite() && value >= minimum
}

fn is_http_url(text: &str) -> bool {
    text.starts_with("http://") || text.starts_with("https://")
}

/// `[A-Za-z0-9_]`.
fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Any `str.isspace()` character or one of `chars`.
fn has_space_or(text: &str, chars: &[char]) -> bool {
    text.chars()
        .any(|c| py_text::is_space(c) || chars.contains(&c))
}

/// `re.fullmatch(r"[a-z0-9][a-z0-9_-]{0,63}", source)`.
fn is_source_id(source: &str) -> bool {
    let bytes = source.as_bytes();
    (1..=64).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// `re.fullmatch(r"(?=.{1,253}\Z)[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)+", host)`:
/// at least two dot-separated labels of 1 to 63 of `[a-z0-9-]`, not starting or ending with
/// `-`, at most 253 characters in all.
fn is_dns_name(host: &str) -> bool {
    let label = |label: &str| {
        let bytes = label.as_bytes();
        (1..=63).contains(&bytes.len())
            && bytes
                .iter()
                .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && bytes.first() != Some(&b'-')
            && bytes.last() != Some(&b'-')
    };
    host.len() <= 253 && host.contains('.') && host.split('.').all(label)
}

/// `repr(value)` for a float.
fn float_repr(value: f64) -> String {
    if value.is_nan() {
        "nan".to_string()
    } else if value.is_infinite() {
        if value > 0.0 { "inf" } else { "-inf" }.to_string()
    } else {
        py_json::float_repr(value)
    }
}
