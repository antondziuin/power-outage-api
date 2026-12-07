//! The Rust API that rust/app uses: `tune` on a rusqlite connection, as `Database` calls it
//! (tests/test_arm_performance.py). The recorded `tune_in` cases prove `tune_with` against the
//! original; these check the process-environment entry points.

use sqlite_tuning_rs::port::api::{self, SqliteSettings};

fn pragma(conn: &rusqlite::Connection, name: &str) -> i64 {
    conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
        .unwrap_or(i64::MIN)
}

fn environment_is_clean() -> bool {
    [
        "POWER_SQLITE_SYNCHRONOUS",
        "POWER_SQLITE_CACHE_MIB",
        "POWER_SQLITE_MMAP_MIB",
    ]
    .iter()
    .all(|name| std::env::var_os(name).is_none())
}

#[test]
fn tune_applies_the_defaults_to_a_wal_database() {
    if !environment_is_clean() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("sqlite-tuning-rs-api-{}", std::process::id()));
    std::fs::create_dir_all(&dir).ok();
    let conn = rusqlite::Connection::open(dir.join("dtek.db")).ok();
    let conn = conn.as_ref().map(|conn| {
        conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
            .ok();
        assert!(api::tune(conn).is_ok());
        (
            pragma(conn, "synchronous"),
            pragma(conn, "cache_size"),
            pragma(conn, "mmap_size"),
            pragma(conn, "temp_store"),
        )
    });
    std::fs::remove_dir_all(&dir).ok();
    assert_eq!(
        conn,
        Some((2, -64 * 1024, api::DEFAULT_MMAP_MIB * 1024 * 1024, 2))
    );
}

#[test]
fn settings_reads_the_process_environment() {
    if !environment_is_clean() {
        return;
    }
    assert_eq!(
        api::settings(),
        Ok(SqliteSettings {
            synchronous: "FULL",
            cache_mib: 64,
            mmap_mib: api::DEFAULT_MMAP_MIB,
        })
    );
}

#[test]
fn settings_from_validates_like_the_original() {
    let env = |pairs: &'static [(&'static str, &'static str)]| {
        move |name: &str| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_string())
        }
    };
    let normal = api::settings_from(env(&[
        ("POWER_SQLITE_SYNCHRONOUS", " normal "),
        ("POWER_SQLITE_CACHE_MIB", "1_000"),
        ("POWER_SQLITE_MMAP_MIB", "-0"),
    ]));
    assert_eq!(
        normal.map(|s| (s.synchronous, s.cache_mib, s.mmap_mib)),
        Ok(("NORMAL", 1000, 0))
    );
    let rejected = api::settings_from(env(&[("POWER_SQLITE_CACHE_MIB", "lots")]));
    assert_eq!(
        rejected.map_err(|e| e.to_string()),
        Err(
            "ValueError: POWER_SQLITE_CACHE_MIB очікує ціле число МіБ, отримано: 'lots'"
                .to_string()
        )
    );
    let range = api::settings_from(env(&[("POWER_SQLITE_MMAP_MIB", "4097")]));
    assert_eq!(
        range.map_err(|e| e.0),
        Err("POWER_SQLITE_MMAP_MIB має бути від 0 до 4096 МіБ".to_string())
    );
}
