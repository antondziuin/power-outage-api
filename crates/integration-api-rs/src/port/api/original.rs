//! The SQL texts of app/grouped_integration_api.py, written by make_sql.py (do not edit).

pub const FEED_META: &str = "SELECT name,value FROM integration_meta\n        WHERE name IN ('retention_floor','feed_epoch')";
pub const BOUNDARY: &str = "SELECT cursor FROM integration_events\n        WHERE source_id=? AND cursor>? AND cursor<=? ORDER BY cursor LIMIT 1 OFFSET ?";
pub const ADDRESS_EVENTS: &str = "SELECT cursor,event_id,address_id,kind,revision,occurred_at,payload_json,shared_schedule\n        FROM integration_events WHERE source_id=? AND cursor>? AND cursor<=?\n        AND shared_schedule_only IS NOT 1 ORDER BY cursor LIMIT ?";
pub const LATEST_SNAPSHOT: &str =
    "SELECT id FROM snapshots WHERE source_id=? ORDER BY id DESC LIMIT 1";
pub const PREDICATE: &str = "AND (a.settlement, a.street, a.building)>(?,?,?)";
pub const ADDRESSES_HEAD: &str = "SELECT a.address_id,a.source_id,a.settlement,a.street,a.building,\n            a.revision,a.state_json,a.is_stale,a.availability,a.last_checked_at,a.updated_at,a.shared_schedule,\n            f.revision AS fallback_revision,f.payload_json AS fallback_json\n            FROM integration_addresses AS a\n            LEFT JOIN integration_schedule_fallbacks AS f ON f.address_id=a.address_id\n            WHERE a.source_id=? ";
pub const ADDRESSES_TAIL: &str = " ORDER BY a.settlement,a.street,a.building LIMIT ?";
