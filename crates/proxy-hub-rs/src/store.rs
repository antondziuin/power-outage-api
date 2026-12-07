use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};

use crate::config::{ProxyHubConfig, ProxyHubMode};

pub const PROXYHUB_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS proxyhub_settings (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    enabled INTEGER NOT NULL,
    mode TEXT NOT NULL,
    base_url TEXT NOT NULL,
    api_key TEXT NOT NULL DEFAULT '',
    countries TEXT NOT NULL DEFAULT 'UA,PL,DE,NL,CZ,RO',
    allow_any_country INTEGER NOT NULL DEFAULT 1,
    protocols TEXT NOT NULL DEFAULT 'socks5,https,http',
    anonymity TEXT NOT NULL DEFAULT 'anonymous',
    require_https INTEGER NOT NULL DEFAULT 1,
    timeout_ms INTEGER NOT NULL DEFAULT 12000,
    max_retries INTEGER NOT NULL DEFAULT 2,
    sticky_ttl_secs INTEGER NOT NULL DEFAULT 180,
    updated_at TEXT NOT NULL
)";

const SAVE_SQL: &str = "INSERT INTO proxyhub_settings (
    id, enabled, mode, base_url, api_key, countries, allow_any_country,
    protocols, anonymity, require_https, timeout_ms, max_retries, sticky_ttl_secs, updated_at
) VALUES (1, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
ON CONFLICT(id) DO UPDATE SET
    enabled = excluded.enabled,
    mode = excluded.mode,
    base_url = excluded.base_url,
    api_key = excluded.api_key,
    countries = excluded.countries,
    allow_any_country = excluded.allow_any_country,
    protocols = excluded.protocols,
    anonymity = excluded.anonymity,
    require_https = excluded.require_https,
    timeout_ms = excluded.timeout_ms,
    max_retries = excluded.max_retries,
    sticky_ttl_secs = excluded.sticky_ttl_secs,
    updated_at = excluded.updated_at";

pub fn load_proxyhub_settings(
    db_path: &Path,
    fallback: &ProxyHubConfig,
) -> Result<ProxyHubConfig, String> {
    if !db_path.exists() {
        return Ok(fallback.clone().normalized());
    }
    let conn = Connection::open(db_path).map_err(|e| format!("open db: {e}"))?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    let has_table: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'proxyhub_settings'",
            [],
            |_| Ok(true),
        )
        .optional()
        .map_err(|e| format!("query sqlite_master: {e}"))?
        .unwrap_or(false);
    if !has_table {
        return Ok(fallback.clone().normalized());
    }
    let row = conn
        .query_row(
            "SELECT enabled, mode, base_url, api_key, countries, allow_any_country,
                    protocols, anonymity, require_https, timeout_ms, max_retries, sticky_ttl_secs
             FROM proxyhub_settings WHERE id = 1",
            [],
            |r| {
                let enabled: i64 = r.get(0)?;
                let mode: String = r.get(1)?;
                let base_url: String = r.get(2)?;
                let api_key: String = r.get(3)?;
                let countries: String = r.get(4)?;
                let allow_any_country: i64 = r.get(5)?;
                let protocols: String = r.get(6)?;
                let anonymity: String = r.get(7)?;
                let require_https: i64 = r.get(8)?;
                let timeout_ms: i64 = r.get(9)?;
                let max_retries: i64 = r.get(10)?;
                let sticky_ttl_secs: i64 = r.get(11)?;
                Ok(ProxyHubConfig {
                    enabled: enabled != 0,
                    mode: ProxyHubMode::parse(&mode),
                    base_url,
                    api_key,
                    countries: ProxyHubConfig::parse_csv(&countries),
                    allow_any_country: allow_any_country != 0,
                    protocols: ProxyHubConfig::parse_csv(&protocols),
                    anonymity,
                    require_https: require_https != 0,
                    timeout_ms: u64::try_from(timeout_ms).unwrap_or(12_000),
                    max_retries: usize::try_from(max_retries).unwrap_or(2),
                    sticky_ttl_secs: u64::try_from(sticky_ttl_secs).unwrap_or(180),
                })
            },
        )
        .optional()
        .map_err(|e| format!("select proxyhub_settings: {e}"))?;
    Ok(row.unwrap_or_else(|| fallback.clone()).normalized())
}

pub fn save_proxyhub_settings(
    db_path: &Path,
    config: &ProxyHubConfig,
    updated_at: &str,
) -> Result<ProxyHubConfig, String> {
    let cfg = config.clone().normalized();
    let conn = Connection::open(db_path).map_err(|e| format!("open db: {e}"))?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    conn.execute_batch(PROXYHUB_SCHEMA)
        .map_err(|e| format!("create proxyhub_settings: {e}"))?;
    conn.execute(
        SAVE_SQL,
        params![
            i64::from(cfg.enabled),
            cfg.mode.as_str(),
            cfg.base_url,
            cfg.api_key,
            cfg.countries.join(","),
            i64::from(cfg.allow_any_country),
            cfg.protocols.join(","),
            cfg.anonymity,
            i64::from(cfg.require_https),
            i64::try_from(cfg.timeout_ms).unwrap_or(12_000),
            i64::try_from(cfg.max_retries).unwrap_or(2),
            i64::try_from(cfg.sticky_ttl_secs).unwrap_or(180),
            updated_at,
        ],
    )
    .map_err(|e| format!("save proxyhub_settings: {e}"))?;
    Ok(cfg)
}
