//! The schema statements and the feed's column list of `app/integration_db.py`, copied byte
//! for byte by `make_sql.py` (the CREATE texts reach `sqlite_master`). Do not edit.

pub const SCHEMA: [&str; 14] = [
    "CREATE TABLE IF NOT EXISTS integration_addresses (\n        address_id TEXT PRIMARY KEY, source_id TEXT NOT NULL,\n        settlement TEXT NOT NULL, street TEXT NOT NULL, building TEXT NOT NULL,\n        revision INTEGER NOT NULL DEFAULT 0, state_json TEXT,\n        is_stale INTEGER NOT NULL DEFAULT 0, availability TEXT NOT NULL DEFAULT 'available',\n        last_checked_at TEXT, updated_at TEXT NOT NULL,\n        UNIQUE(source_id, settlement, street, building))",
    "DROP INDEX IF EXISTS idx_integration_addresses_street",
    "CREATE INDEX IF NOT EXISTS idx_integration_addresses_source_stale\n        ON integration_addresses(source_id,is_stale)",
    "CREATE INDEX IF NOT EXISTS idx_integration_addresses_freshness\n        ON integration_addresses(is_stale,last_checked_at,address_id)",
    "CREATE TABLE IF NOT EXISTS integration_events (\n        cursor INTEGER PRIMARY KEY AUTOINCREMENT, event_id TEXT NOT NULL UNIQUE,\n        address_id TEXT NOT NULL REFERENCES integration_addresses(address_id),\n        source_id TEXT NOT NULL, kind TEXT NOT NULL, revision INTEGER NOT NULL,\n        occurred_at TEXT NOT NULL, payload_json TEXT NOT NULL)",
    "CREATE INDEX IF NOT EXISTS idx_integration_events_source\n        ON integration_events(source_id,cursor)",
    "CREATE TABLE IF NOT EXISTS integration_grouped_journal_cutovers (\n        source_id TEXT PRIMARY KEY) WITHOUT ROWID",
    "CREATE TABLE IF NOT EXISTS integration_meta (\n        name TEXT PRIMARY KEY, value INTEGER NOT NULL)",
    "CREATE TABLE IF NOT EXISTS integration_schedule_fallbacks (\n        address_id TEXT PRIMARY KEY REFERENCES integration_addresses(address_id) ON DELETE CASCADE,\n        payload_json TEXT, fingerprint TEXT, revision INTEGER NOT NULL, updated_at TEXT NOT NULL)",
    "INSERT OR IGNORE INTO integration_meta(name,value) VALUES('retention_floor',0)",
    "CREATE TABLE IF NOT EXISTS integration_watches (\n        id TEXT PRIMARY KEY, client_id TEXT NOT NULL, source_id TEXT NOT NULL,\n        settlement TEXT NOT NULL, street TEXT NOT NULL, created_at TEXT NOT NULL,\n        expires_at TEXT,\n        UNIQUE(client_id,source_id,settlement,street))",
    "CREATE INDEX IF NOT EXISTS idx_integration_watches_street\n        ON integration_watches(source_id,settlement,street)",
    "CREATE TABLE IF NOT EXISTS integration_codec_dicts (\n        id INTEGER PRIMARY KEY AUTOINCREMENT, source_id TEXT NOT NULL,\n        adler32 INTEGER NOT NULL UNIQUE, format INTEGER NOT NULL DEFAULT 1,\n        created_at TEXT NOT NULL, first_cursor INTEGER NOT NULL,\n        sample_events INTEGER NOT NULL, sample_bytes REAL NOT NULL,\n        zdict BLOB NOT NULL CHECK(length(zdict) BETWEEN 1 AND 32768))",
    "CREATE INDEX IF NOT EXISTS idx_integration_codec_dicts_source\n        ON integration_codec_dicts(source_id,id)",
];
pub const FEED_SCHEMA: [&str; 2] = [
    "CREATE UNIQUE INDEX IF NOT EXISTS idx_integration_addresses_touch\n        ON integration_addresses(touch_seq) WHERE touch_seq IS NOT NULL",
    "CREATE INDEX IF NOT EXISTS idx_integration_addresses_untracked\n        ON integration_addresses(address_id) WHERE touch_seq IS NULL OR content_seq IS NULL",
];
pub const FEED_COLUMNS: &str = "a.address_id,a.source_id,a.settlement,a.street,a.building,a.revision,a.is_stale,a.availability,\n    a.last_checked_at,a.updated_at,a.touch_seq,COALESCE(a.content_seq,a.touch_seq) AS content_seq,\n    typeof(a.state_json)='null' AS state_missing,\n    CASE WHEN COALESCE(a.content_seq,a.touch_seq)>? THEN a.state_json END AS state_json,\n    f.address_id IS NOT NULL AS has_reference,\n    CASE WHEN COALESCE(a.content_seq,a.touch_seq)>? THEN f.payload_json END AS fallback_json,\n    f.revision AS fallback_revision\n    FROM integration_addresses a LEFT JOIN integration_schedule_fallbacks f ON f.address_id=a.address_id";
