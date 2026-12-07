//! The SQL texts and messages of `app/service_auth.py` (and the limiter's of
//! `app/client_api.py`), written by `make_sql.py` from the original's source (do not edit).

#[rustfmt::skip]
pub const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS integration_clients (\n    id TEXT PRIMARY KEY,\n    name TEXT NOT NULL UNIQUE COLLATE NOCASE,\n    enabled INTEGER NOT NULL DEFAULT 1 CHECK(enabled IN (0,1)),\n    scopes TEXT NOT NULL,\n    allowed_sources TEXT NOT NULL,\n    max_watches INTEGER NOT NULL DEFAULT 100 CHECK(max_watches BETWEEN 0 AND 5000),\n    token_hash TEXT UNIQUE,\n    created_at TEXT NOT NULL,\n    updated_at TEXT NOT NULL,\n    last_used_at TEXT\n)";
#[rustfmt::skip]
pub const BOT_ROWS: &str = "SELECT id,allowed_sources FROM integration_clients\n                WHERE name IN ('dtek-bot-production-main-api','dtek-bot-staging-main-api')";
#[rustfmt::skip]
pub const INSERT: &str = "INSERT INTO integration_clients\n                    (id,name,scopes,allowed_sources,max_watches,token_hash,created_at,updated_at)\n                    VALUES (?,?,?,?,?,?,?,?)";
#[rustfmt::skip]
pub const NAME: &str = "Назва інтеграції має містити від 1 до 100 символів без керівних знаків";
#[rustfmt::skip]
pub const SCOPES_INVALID: &str = "Оберіть унікальні дозволи зі списку дозволів інтеграцій";
#[rustfmt::skip]
pub const SOURCES_INVALID: &str = "Потрібен явний список унікальних джерел інтеграції";
#[rustfmt::skip]
pub const WATCHES_INVALID: &str = "Ліміт вулиць інтеграції має бути від 0 до 5000";
#[rustfmt::skip]
pub const PAGE_INVALID: &str = "Некоректна сторінка інтеграцій";
#[rustfmt::skip]
pub const NAME_TAKEN: &str = "Інтеграція з такою назвою вже існує";
#[rustfmt::skip]
pub const FIELDS_INVALID: &str = "Некоректні поля інтеграції";
#[rustfmt::skip]
pub const ENABLED_INVALID: &str = "Стан інтеграції має бути true/false";
#[rustfmt::skip]
pub const TOKEN_REQUIRED: &str = "Потрібен службовий токен інтеграції";
#[rustfmt::skip]
pub const SCOPE_MISSING: &str = "Інтеграція не має потрібного дозволу";
#[rustfmt::skip]
pub const TOO_MANY: &str = "Забагато запитів. Спробуйте трохи пізніше";
