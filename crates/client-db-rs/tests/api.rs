//! The typed Rust API on what the recorded scripts do not reach: the system clock and token
//! source (real `secrets.token_urlsafe` tokens), threads sharing one store, and the digest.
//! Expected values were computed with CPython 3.13.

use client_db_rs::port::api::{
    ADDRESS_LIMIT_REACHED, ClientStore, DEFAULT_ADDRESS_LIMIT, Record, UserQuery, digest,
};
use db_rs::port::api::Database;
use py_value::{PyInt, PyValue};
use std::sync::Arc;

fn store() -> Arc<ClientStore> {
    let db = Database::open(":memory:", "dtek-kyiv").ok().map(Arc::new);
    let db = db.unwrap_or_else(|| unreachable!("an in-memory database opens"));
    Arc::new(ClientStore::new(db).unwrap_or_else(|e| unreachable!("{e}")))
}

fn telegram_user(id: i64, name: &str) -> Record {
    Record::from([
        ("id".to_string(), PyValue::Int(PyInt::Small(id))),
        ("first_name".to_string(), PyValue::Str(name.to_string())),
    ])
}

#[test]
fn digest_is_sha256_hex_of_the_utf8_text() {
    // hashlib.sha256("dtek_session_тест".encode("utf-8")).hexdigest()
    assert_eq!(
        digest("dtek_session_тест"),
        "b117637026f84bec35aa0d26c8cc4642a64da152ba16a4ca82871a3c9b58347c"
    );
}

#[test]
fn system_tokens_authenticate_and_only_their_hashes_are_stored() {
    let clients = store();
    let login = clients.login(&telegram_user(42, "Тарас"));
    let (session, user) = login.unwrap_or_else(|e| unreachable!("{e}"));
    assert!(session.starts_with("dtek_session_") && session.len() == 13 + 43);
    assert_eq!(
        user.get("address_limit").map(PyValue::py_str),
        Some(DEFAULT_ADDRESS_LIMIT.to_string())
    );
    let token = clients.issue_token(1).unwrap_or_default();
    assert!(token.starts_with("dtek_api_") && token.len() == 9 + 43);
    for (credential, session_only, known) in [
        (&session, false, true),
        (&token, false, true),
        (&token, true, false),
    ] {
        let found = clients.authenticate(credential, session_only);
        assert_eq!(found.map(|u| u.is_some()).ok(), Some(known));
    }
    let hashes = clients.db.read(|conn| {
        let mut stmt = conn
            .prepare("SELECT token_hash FROM client_credentials ORDER BY token_hash")
            .map_err(|e| py_sqlite::error(&e))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| py_sqlite::error(&e))?;
        Ok(rows.filter_map(Result::ok).collect::<Vec<_>>())
    });
    let mut expected = vec![digest(&session), digest(&token)];
    expected.sort();
    assert_eq!(hashes.ok(), Some(expected));
    // A second login keeps the API token (the Web App never revokes it).
    let again = clients.login(&telegram_user(42, "Тарас"));
    assert!(again.is_ok_and(|(s, u)| s != session && u.get("has_api_token").is_some_and(PyValue::truthy)));
}

#[test]
fn the_quota_holds_across_threads() {
    let clients = store();
    assert!(clients.login(&telegram_user(7, "Олег")).is_ok());
    let outcomes: Vec<Result<Record, py_value::PyError>> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..8)
            .map(|n| {
                let clients = Arc::clone(&clients);
                scope.spawn(move || {
                    clients.link_address(1, "dtek-kyiv", "", "вул. А", &n.to_string(), "")
                })
            })
            .collect();
        workers.into_iter().filter_map(|w| w.join().ok()).collect()
    });
    assert_eq!(outcomes.iter().filter(|o| o.is_ok()).count(), 3);
    assert!(
        outcomes
            .iter()
            .filter_map(|o| o.as_ref().err())
            .all(|e| e.class == ADDRESS_LIMIT_REACHED)
    );
    let page = clients.users(&UserQuery::default());
    let users = page.map(|p| p.users).unwrap_or_default();
    let links = users.first().and_then(|u| u.get("subscriptions").cloned());
    assert!(matches!(links.as_ref(), Some(PyValue::List(items)) if items.len() == 3));
    // The store's notification store shares the connection and the schema.
    assert_eq!(
        clients.notifications.telegram_blocked_at(1).ok(),
        Some(None)
    );
}
