//! The typed Rust API on what the recorded scripts do not reach: the system clock and token
//! source, threads sharing one store, and the pure helpers. Values were computed with CPython
//! 3.13 (`datetime.fromtimestamp`, `re.sub`).

use db_rs::port::api::Database;
use notifications_rs::port::api::{
    self, Env, NotificationStore, Street, check_street, iso_time, redact, token_urlsafe,
};
use std::sync::Arc;

#[test]
fn tokens_are_url_safe_base64_of_the_requested_bytes() {
    for (bytes, length) in [(18, 24), (32, 43), (0, 0)] {
        let token = token_urlsafe(bytes).unwrap_or_default();
        assert_eq!(token.len(), length);
        assert!(
            token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
    }
    assert_ne!(token_urlsafe(32).ok(), token_urlsafe(32).ok());
}

#[test]
fn notice_times_round_microseconds_half_even_then_drop_them() {
    // datetime.fromtimestamp(x, timezone.utc).isoformat(timespec="seconds")
    let cases = [
        (1_700_000_000.0, "2023-11-14T22:13:20+00:00"),
        (1_700_000_000.9999996, "2023-11-14T22:13:21+00:00"),
        (1_700_000_000.4999995, "2023-11-14T22:13:20+00:00"),
        (0.0, "1970-01-01T00:00:00+00:00"),
        (-0.5, "1969-12-31T23:59:59+00:00"),
    ];
    for (now, text) in cases {
        assert_eq!(iso_time(now).as_deref(), Ok(text), "{now}");
    }
    assert_eq!(iso_time(f64::NAN).map_err(|e| e.class), Err("ValueError"));
}

#[test]
fn redaction_matches_python_re_sub() {
    let cases = [
        (
            "GET https://api.telegram.org/bot1:x/getMe Bearer abc",
            "GET https://api.telegram.org/bot[redacted]/getMe Bearer [redacted]",
        ),
        (
            "HTTPſ://APİ.TELEGRAM.ORG/BOTx",
            "HTTPſ://APİ.TELEGRAM.ORG/BOT[redacted]",
        ),
        (
            "Bearer\u{2003}\u{2003}tok\u{2003}x",
            "Bearer\u{2003}\u{2003}[redacted]\u{2003}x",
        ),
        ("Bearer \u{200b}", "Bearer [redacted]"),
        ("no secrets", "no secrets"),
    ];
    for (error, expected) in cases {
        assert_eq!(redact(error), expected);
    }
    assert_eq!(redact(&"я".repeat(600)).chars().count(), 500);
}

#[test]
fn street_pairs_are_checked_as_the_original_checks_them() {
    assert!(check_street("", "вул. А").is_ok());
    assert!(check_street("місто", "").is_ok());
    let fail = |a: &str, b: &str| check_street(a, b).map_err(|e| e.message);
    assert_eq!(
        fail(" ", "\u{3000}"),
        Err("Empty settlement/street pair".into())
    );
    assert_eq!(
        fail("a\u{1f}", "b"),
        Err("Invalid settlement/street pair".into())
    );
    assert_eq!(
        fail(&"й".repeat(513), "b"),
        Err("Invalid settlement/street pair".into())
    );
    assert!(check_street(&"й".repeat(512), "b").is_ok());
}

/// A store on a fresh database with one owner link of (``, `вул. А`), made by SQL as the
/// recorded scripts make it.
fn store() -> Arc<NotificationStore> {
    let db = Database::open(":memory:", "dtek-kyiv").ok().map(Arc::new);
    let db = db.unwrap_or_else(|| unreachable!("an in-memory database opens"));
    let addresses = address_db_rs::port::api::AddressStore::new(Arc::clone(&db));
    assert!(addresses.is_ok());
    let at = "2026-01-01T00:00:00+00:00";
    let setup = db.transaction(|conn| {
        conn.execute_batch(
            "CREATE TABLE client_users(id INTEGER PRIMARY KEY, telegram_id INTEGER, enabled INTEGER NOT NULL DEFAULT 1);
             CREATE TABLE client_subscriptions(id INTEGER PRIMARY KEY, user_id INTEGER, address_subscription_id INTEGER,
                 label TEXT NOT NULL DEFAULT '', enabled INTEGER NOT NULL DEFAULT 1, updated_at TEXT);
             INSERT INTO client_users(id, telegram_id) VALUES (1, 12345);",
        )
        .map_err(|e| py_sqlite::error(&e))?;
        conn.execute(
            "INSERT INTO address_subscriptions(source_id,settlement,street,building,admin_managed,created_at,updated_at)
             VALUES ('dtek-kyiv','','вул. А','1',0,?1,?1)",
            [at],
        )
        .map_err(|e| py_sqlite::error(&e))?;
        conn.execute(
            "INSERT INTO client_subscriptions(user_id,address_subscription_id) VALUES (1,1)",
            [],
        )
        .map_err(|e| py_sqlite::error(&e))?;
        Ok(())
    });
    assert!(setup.is_ok());
    let notices = NotificationStore::with_env(db, Env::system());
    Arc::new(notices.unwrap_or_else(|e| unreachable!("{e}")))
}

#[test]
fn concurrent_collectors_create_one_notice_per_episode() {
    let notices = store();
    let missing: Vec<Street> = vec![(String::new(), "вул. А".to_string())];
    let created: i64 = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let (notices, missing) = (Arc::clone(&notices), missing.clone());
                scope.spawn(move || {
                    notices
                        .sync_catalog("dtek-kyiv", &missing, &[], None)
                        .unwrap_or(-100)
                })
            })
            .collect();
        workers.into_iter().map(|w| w.join().unwrap_or(-100)).sum()
    });
    assert_eq!(created, 1);
    let page = notices.list(1, true, 50, 0);
    assert_eq!(page.map(|p| p.notifications.len()).ok(), Some(1));
    let pending = notices.pending_delivery("telegram", 20);
    assert_eq!(pending.map(|rows| rows.len()).ok(), Some(1));
    // The system token source: a claim holds a 24-character token (18 bytes).
    let claim = notices.claim_delivery(1, "telegram", 60);
    let token = claim
        .ok()
        .flatten()
        .and_then(|row| row.get("delivery_token").map(|t| t.py_str()));
    assert_eq!(token.map(|t| t.len()), Some(24));
    let streets = notices.subscription_streets("dtek-kyiv");
    assert_eq!(streets.map(|s| s.len()).ok(), Some(1));
    assert_eq!(api::CHANNELS, ["mqtt", "telegram"]);
}
