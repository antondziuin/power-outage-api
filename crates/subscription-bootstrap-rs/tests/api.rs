//! The typed Rust API on what the recorded scripts reach only through the harness: the system
//! clock, a manager and authenticator of the caller's own, the rollback of a failed batch, the
//! router's error mapping, `uuid.UUID`'s parsing and the validation errors as `ErrorDetail`
//! values. Expected values were computed with CPython 3.13 and pydantic 2.12.5.

use db_rs::port::api::Database;
use py_value::{PyError, PyInt, PyValue};
use pydantic_compat::{ErrorDetail, Loc};
use rusqlite::Connection;
use sources_rs::port::api::{Source, builtin_sources};
use std::sync::Arc;
use subscription_bootstrap_rs::port::api::{
    Authorize, BootstrapError, Manager, SubscriptionBootstrap, digest, model::uuid_text, pending,
    validate_request,
};

/// `str(uuid.UUID(text))` or its `ValueError` text, from CPython 3.13.
#[rustfmt::skip]
const UUIDS: &[(&str, Result<&str, &str>)] = &[
    ("6f1c2b3a-0d4e-4f5a-9b8c-7d6e5f4a3b2c", Ok("6f1c2b3a-0d4e-4f5a-9b8c-7d6e5f4a3b2c")),
    ("6F1C2B3A-0D4E-4F5A-9B8C-7D6E5F4A3B2C", Ok("6f1c2b3a-0d4e-4f5a-9b8c-7d6e5f4a3b2c")),
    ("6f1c2b3a0d4e4f5a9b8c7d6e5f4a3b2c", Ok("6f1c2b3a-0d4e-4f5a-9b8c-7d6e5f4a3b2c")),
    ("{6f1c2b3a-0d4e-4f5a-9b8c-7d6e5f4a3b2c}", Ok("6f1c2b3a-0d4e-4f5a-9b8c-7d6e5f4a3b2c")),
    ("urn:uuid:6f1c2b3a-0d4e-4f5a-9b8c-7d6e5f4a3b2c", Ok("6f1c2b3a-0d4e-4f5a-9b8c-7d6e5f4a3b2c")),
    ("uuid:6f1c2b3a-0d4e-4f5a-9b8c-7d6e5f4a3b2c", Ok("6f1c2b3a-0d4e-4f5a-9b8c-7d6e5f4a3b2c")),
    ("{{6f1c2b3a-0d4e-4f5a-9b8c-7d6e5f4a3b2c}}", Ok("6f1c2b3a-0d4e-4f5a-9b8c-7d6e5f4a3b2c")),
    ("uurn:uid:aaaaaaaaaaaaaaaaaaaaaaaaaaa", Err("badly formed hexadecimal UUID string")),
    ("0xffffffffffffffffffffffffffffff", Ok("00ffffff-ffff-ffff-ffff-ffffffffffff")),
    ("0X_11111111111111111111111111111", Ok("00011111-1111-1111-1111-111111111111")),
    ("+1111111111111111111111111111111", Ok("01111111-1111-1111-1111-111111111111")),
    ("+-111111111111111111111111111111", Err("badly formed hexadecimal UUID string")),
    ("-1111111111111111111111111111111", Err("badly formed hexadecimal UUID string")),
    (" aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", Ok("0aaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa")),
    ("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\u{b}", Ok("0aaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa")),
    ("\u{a0}aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", Ok("0aaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa")),
    ("\u{2003}bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", Ok("0bbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb")),
    ("\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}\u{661}", Ok("11111111-1111-1111-1111-111111111111")),
    ("\u{660}xcccccccccccccccccccccccccccccc", Ok("00cccccc-cccc-cccc-cccc-cccccccccccc")),
    ("\u{ff21}aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", Err("invalid literal for int() with base 16: '\u{ff21}aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'")),
    ("1_233333333333333333333333333333", Ok("01233333-3333-3333-3333-333333333333")),
    ("_1111111111111111111111111111111", Err("invalid literal for int() with base 16: '_1111111111111111111111111111111'")),
    ("1111111111111111111111111111111_", Err("invalid literal for int() with base 16: '1111111111111111111111111111111_'")),
    ("1__23333333333333333333333333333", Err("invalid literal for int() with base 16: '1__23333333333333333333333333333'")),
    ("gggggggggggggggggggggggggggggggg", Err("invalid literal for int() with base 16: 'gggggggggggggggggggggggggggggggg'")),
    ("'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", Err("invalid literal for int() with base 16: \"'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"")),
    ("'\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", Err("invalid literal for int() with base 16: '\\'\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'")),
    ("\u{0}aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", Err("invalid literal for int() with base 16: '\\x00aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'")),
    ("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\u{1c}", Err("invalid literal for int() with base 16: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\\x1c'")),
    ("\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}\u{e0000}", Err("invalid literal for int() with base 16: '\\U000e0000\\U000e0000\\U000e0000\\U000e0000\\U000e0000\\U000e0000\\U000e0000\\U000e0000\\U000e0000\\U000e0000\\U000e0000\\U000e0000\\U000e0000\\U000e0000\\U000e0000\\U000e0000\\U000e0000\\U000e0000\\U000e0000\\U000e000")),
    ("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", Err("badly formed hexadecimal UUID string")),
    ("", Err("badly formed hexadecimal UUID string")),
    ("{}", Err("badly formed hexadecimal UUID string")),
    ("00000000000000000000000000000000", Ok("00000000-0000-0000-0000-000000000000")),
    ("ffffffffffffffffffffffffffffffff", Ok("ffffffff-ffff-ffff-ffff-ffffffffffff")),
    ("+0000000000000000000000000000000", Ok("00000000-0000-0000-0000-000000000000")),
    ("0x", Err("badly formed hexadecimal UUID string")),
    ("0x______________________________", Err("invalid literal for int() with base 16: '0x______________________________'")),
    ("\u{85}ddddddddddddddddddddddddddddddd", Ok("0ddddddd-dddd-dddd-dddd-dddddddddddd")),
];

struct Sources(Vec<Source>);

impl Manager for Sources {
    fn source(&self, source_id: &str) -> Option<Source> {
        self.0.iter().find(|s| s.id == source_id).cloned()
    }

    fn supported(&self, source_id: &str) -> bool {
        source_id.starts_with("dtek-")
    }
}

/// Refuses the token "revoked"; any other caller passes.
struct Auth;

impl Authorize for Auth {
    fn authorize_mutation(
        &self,
        _conn: &Connection,
        _client_id: &str,
        token: &str,
        _scope: &str,
    ) -> Result<(), PyError> {
        if token == "revoked" {
            return Err(PyError::new(
                "PermissionError",
                "Service permissions changed",
            ));
        }
        Ok(())
    }
}

fn parse(text: &str) -> PyValue {
    py_value::loads(text).unwrap_or_else(|e| unreachable!("{e:?}"))
}

fn sql(db: &Database, statement: &str) {
    let done = db.transaction(|conn| {
        conn.execute_batch(statement)
            .map_err(|e| PyError::new("OperationalError", e.to_string()))
    });
    done.unwrap_or_else(|e| unreachable!("{e}"));
}

fn count(db: &Database, table: &str) -> i64 {
    let sql = format!("SELECT count(*) FROM {table}");
    let counted = db.read(|conn| {
        conn.query_row(&sql, [], |row| row.get::<_, i64>(0))
            .map_err(|e| PyError::new("OperationalError", e.to_string()))
    });
    counted.unwrap_or_else(|e| unreachable!("{e}"))
}

fn bootstrap() -> SubscriptionBootstrap<Sources, Auth> {
    let db = Database::open(":memory:", "dtek-kyiv").ok().map(Arc::new);
    let db = db.unwrap_or_else(|| unreachable!("an in-memory database opens"));
    sql(
        &db,
        "CREATE TABLE integration_clients (id TEXT PRIMARY KEY, allowed_sources TEXT NOT NULL);
         CREATE TABLE integration_addresses (address_id TEXT PRIMARY KEY, source_id TEXT,
             settlement TEXT, street TEXT, building TEXT);
         INSERT INTO integration_clients VALUES ('c1', '[\"dtek-kyiv\"]');",
    );
    let made = SubscriptionBootstrap::new(Sources(builtin_sources()), Auth, db);
    made.unwrap_or_else(|e| unreachable!("{e}"))
}

/// A batch of owners, each with buildings and their legacy binding ids.
fn batch(
    id: &str,
    owners: &[(i64, &[(&str, &str)])],
) -> subscription_bootstrap_rs::port::api::BootstrapRequest {
    let owners: Vec<String> = owners
        .iter()
        .map(|(telegram_id, rows)| {
            let rows: Vec<String> = rows
                .iter()
                .map(|(building, binding)| {
                    format!(
                        r#"{{"source_id": "dtek-kyiv", "street": "вул. Тестова", "building": "{building}", "external_ids": ["{binding}"]}}"#
                    )
                })
                .collect();
            format!(r#"{{"telegram_id": {telegram_id}, "addresses": [{}]}}"#, rows.join(","))
        })
        .collect();
    let text = format!(
        r#"{{"bootstrap_id": "{id}", "bot_id": 111111, "owners": [{}]}}"#,
        owners.join(",")
    );
    validate_request(&parse(&text)).unwrap_or_else(|e| unreachable!("{e:?}"))
}

const ID: &str = "6F1C2B3A-0D4E-4F5A-9B8C-7D6E5F4A3B2C";

#[test]
fn uuid_text_is_cpython_uuid_str() {
    for (text, expected) in UUIDS {
        let got = uuid_text(text);
        assert_eq!(
            got,
            expected.map(str::to_string).map_err(str::to_string),
            "uuid.UUID({text:?})"
        );
    }
}

#[test]
fn errors_come_in_pydantic_order_with_their_locations() {
    let value = parse(
        r#"{"owners": [{"telegram_id": 0, "addresses": [], "z": 1}, {"telegram_id": 4503599627370496, "addresses": null},
            {"telegram_id": 1.0, "addresses": [1]}, {"telegram_id": "5"}, {"addresses": []}], "bot_id": true}"#,
    );
    let Err(error) = validate_request(&value) else {
        unreachable!("the body is invalid")
    };
    let loc = |items: &[&str]| -> Vec<Loc> {
        items
            .iter()
            .map(|i| i.parse().map_or_else(|_| Loc::Key((*i).into()), Loc::Index))
            .collect()
    };
    let detail = |kind, at: &[&str], msg: &str| ErrorDetail {
        kind,
        loc: loc(at),
        msg: msg.to_string(),
    };
    let expected = vec![
        detail("missing", &["bootstrap_id"], "Field required"),
        detail("int_type", &["bot_id"], "Input should be a valid integer"),
        detail(
            "greater_than",
            &["owners", "0", "telegram_id"],
            "Input should be greater than 0",
        ),
        detail(
            "extra_forbidden",
            &["owners", "0", "z"],
            "Extra inputs are not permitted",
        ),
        detail(
            "less_than",
            &["owners", "1", "telegram_id"],
            "Input should be less than 4503599627370496",
        ),
        detail(
            "list_type",
            &["owners", "1", "addresses"],
            "Input should be a valid list",
        ),
        detail(
            "int_type",
            &["owners", "2", "telegram_id"],
            "Input should be a valid integer",
        ),
        detail(
            "model_type",
            &["owners", "2", "addresses", "0"],
            "Input should be a valid dictionary or instance of ImportAddress",
        ),
        detail(
            "int_type",
            &["owners", "3", "telegram_id"],
            "Input should be a valid integer",
        ),
        detail("missing", &["owners", "3", "addresses"], "Field required"),
        detail("missing", &["owners", "4", "telegram_id"], "Field required"),
    ];
    assert_eq!(error.title, "BootstrapRequest");
    assert_eq!(error.errors, expected);
    // The before-validator raises alone, before any field is read.
    let many = format!(
        r#"{{"bot_id": "x", "owners": [{}]}}"#,
        vec!["0"; 5001].join(",")
    );
    let Err(error) = validate_request(&parse(&many)) else {
        unreachable!("too many owners")
    };
    assert_eq!(
        error.errors,
        [detail("value_error", &[], "Value error, Too many owners")]
    );
    // The after-validator canonicalizes the id.
    let body = batch(ID, &[(5, &[("1", "a")])]);
    assert_eq!(body.bootstrap_id, ID.to_lowercase());
}

#[test]
fn the_snapshot_digest_ignores_owner_address_and_binding_order() {
    let one = batch(ID, &[(7, &[("1", "a"), ("2", "b")]), (5, &[("3", "c")])]);
    let other = batch(ID, &[(5, &[("3", "c")]), (7, &[("2", "b"), ("1", "a")])]);
    assert_eq!(digest(&one), digest(&other));
    assert_eq!(digest(&one).len(), 64);
    let changed = batch(ID, &[(5, &[("3", "c")]), (7, &[("2", "b"), ("1", "z")])]);
    assert_ne!(digest(&one), digest(&changed));
}

#[test]
fn apply_writes_one_receipt_on_the_system_clock_and_replays_it() {
    let boot = bootstrap();
    assert_eq!(boot.status("c1", "t"), Ok(pending()));
    let body = batch(
        ID,
        &[(123, &[("1", "a"), ("2", "b"), ("3", "c"), ("4", "d")])],
    );
    let first = boot
        .apply(&body, "c1", "t")
        .unwrap_or_else(|e| unreachable!("{e:?}"));
    let result = first.get("result").cloned().unwrap_or(PyValue::Null);
    assert_eq!(
        result.get("limits_increased_count"),
        Some(&PyValue::Int(PyInt::Small(1)))
    );
    assert_eq!(boot.status("c1", "t"), Ok(first.clone()));
    // A replay of the same snapshot is the stored receipt: nothing is written again.
    let replay = boot
        .apply(&body, "c1", "t")
        .unwrap_or_else(|e| unreachable!("{e:?}"));
    assert_eq!(replay, first);
    assert_eq!(count(boot.db(), "client_subscriptions"), 4);
    let completed = boot.db().read(|conn| {
        conn.query_row(
            "SELECT completed_at, source_ids_json FROM integration_subscription_bootstraps",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .map_err(|e| PyError::new("OperationalError", e.to_string()))
    });
    let (at, sources) = completed.unwrap_or_else(|e| unreachable!("{e}"));
    assert!(at.ends_with("+00:00") && at.len() == 25 && !at.starts_with("2026-01-01"));
    assert_eq!(sources, r#"["dtek-kyiv"]"#);
    // Another snapshot conflicts (409); changed sources and a revoked key refuse (403).
    let other = batch(
        "0a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d",
        &[(123, &[("1", "a")])],
    );
    let conflict = boot.apply(&other, "c1", "t");
    let Err(error @ BootstrapError::Conflict(_)) = conflict else {
        unreachable!("another snapshot")
    };
    assert_eq!(
        error.http(),
        Some((409, parse(r#"{"code": "bootstrap_conflict"}"#)))
    );
    let Err(revoked) = boot.apply(&body, "c1", "revoked") else {
        unreachable!("a revoked key")
    };
    assert_eq!(
        revoked.http(),
        Some((403, parse(r#"{"code": "service_access_changed"}"#)))
    );
    sql(
        boot.db(),
        "UPDATE integration_clients SET allowed_sources='[\"dtek-kyiv-oblast\"]'",
    );
    let changed = boot.status("c1", "t").map_err(BootstrapError::Py);
    let refused = changed.err().and_then(|e| e.http());
    assert_eq!(refused.map(|(status, _)| status), Some(403));
    let broken = BootstrapError::Py(PyError::new("OperationalError", "disk I/O error"));
    assert_eq!(broken.http(), None);
    // ADR-021 fix: the digest's UnicodeEncodeError (a lone surrogate in an external id) is the
    // import route's 422; another ValueError (a damaged stored receipt) still propagates.
    let unencodable = BootstrapError::Py(PyError::new(
        "UnicodeEncodeError",
        "'utf-8' codec can't encode character '\\ud800' in position 9: surrogates not allowed",
    ));
    assert_eq!(
        unencodable.http(),
        Some((422, PyValue::Str("Некоректні параметри інтеграції".into())))
    );
    let damaged = BootstrapError::Py(PyError::new(
        "JSONDecodeError",
        "Expecting value: line 1 column 1 (char 0)",
    ));
    assert_eq!(damaged.http(), None);
}

#[test]
fn a_later_owner_conflict_rolls_back_every_owner_and_the_receipt() {
    let boot = bootstrap();
    // The second owner reuses the first owner's binding for another address.
    let body = batch(
        ID,
        &[(123, &[("1", "a"), ("2", "b")]), (456, &[("9", "a")])],
    );
    let Err(BootstrapError::Conflict(detail)) = boot.apply(&body, "c1", "t") else {
        unreachable!("the binding is taken")
    };
    assert_eq!(
        detail.get("code"),
        Some(&PyValue::Str("bootstrap_validation_failed".into()))
    );
    let owners = match detail.get("owners") {
        Some(PyValue::List(owners)) => owners.clone(),
        _ => Vec::new(),
    };
    assert_eq!(owners.len(), 1);
    assert_eq!(
        owners[0].get("telegram_id"),
        Some(&PyValue::Int(PyInt::Small(456)))
    );
    for table in [
        "client_users",
        "client_subscriptions",
        "integration_subscription_links",
        "integration_subscription_bootstraps",
    ] {
        assert_eq!(count(boot.db(), table), 0, "{table}");
    }
    assert_eq!(boot.status("c1", "t"), Ok(pending()));
}
