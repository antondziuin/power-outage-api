//! The typed API on hand-made rows: `bot_errors`, `guard_admin`, `_decode_catalog`,
//! `read_catalog` with its cache, and `telegram_compat` with the number-as-text decoding. The
//! recorded cases (tests/cases.rs) are the proof against the original; these pin the API that
//! rust/app uses.

use bot_store_rs::port::api::{
    Authorize, BotError, BotStore, CatalogCache, Compat, LONE_SURROGATE, PyError, PyValue, Row,
    VALUE_ERRORS, bot_errors, decode_catalog, read_catalog, surrogates, telegram_compat,
};
use rusqlite::Connection;
use rusqlite::types::{Value, ValueRef};
use sources_rs::port::api::Source;
use std::collections::BTreeSet;

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

fn source(id: &str, region: &str) -> Source {
    Source {
        id: id.into(),
        name: id.into(),
        provider: "p".into(),
        region: region.into(),
        url: "https://x.invalid/".into(),
        adapter: "dtek".into(),
        enabled: true,
        poll_interval: None,
        fetcher: None,
    }
}

struct NoAuth;

impl Authorize for NoAuth {
    fn authorize_mutation(&self, _: &Connection, _: &str, _: &str, _: &str) -> Result<(), PyError> {
        Ok(())
    }
}

#[test]
fn bot_errors_maps_classes_like_the_context_manager() {
    let http = |class: &'static str| bot_errors(BotError::Py(PyError::new(class, "x"))).to_string();
    assert_eq!(http("KeyError"), "HTTPException: 404 not_found");
    assert_eq!(http("ClientDisabled"), "HTTPException: 403 user_disabled");
    assert_eq!(
        http("AddressLimitReached"),
        "HTTPException: 409 address_limit_reached"
    );
    assert_eq!(
        http("PermissionError"),
        "HTTPException: 403 service_access_changed"
    );
    for class in [
        "ValueError",
        "JSONDecodeError",
        "UnicodeDecodeError",
        "CursorExpired",
    ] {
        assert_eq!(http(class), "HTTPException: 422 invalid_request");
    }
    for class in [
        "TypeError",
        "OperationalError",
        "UndecodableValue",
        "RecursionError",
    ] {
        assert_eq!(http(class), format!("{class}: x"));
    }
    let paused = BotError::Http {
        status: 409,
        code: "admin_collection_paused",
    };
    assert_eq!(bot_errors(paused.clone()), paused);
}

#[test]
fn guard_admin_refuses_paused_or_archived_managed_addresses() {
    type Store = BotStore<NoAuth>;
    let (one, zero) = (Value::Integer(1), Value::Integer(0));
    assert!(Store::guard_admin(None).is_ok());
    assert!(Store::guard_admin(Some([&one, &one, &zero])).is_ok());
    assert!(Store::guard_admin(Some([&zero, &zero, &one])).is_ok());
    for flags in [[&one, &zero, &zero], [&one, &one, &one]] {
        let refused = Store::guard_admin(Some(flags)).expect_err("paused");
        assert_eq!(
            refused.to_string(),
            "HTTPException: 409 admin_collection_paused"
        );
    }
}

#[test]
fn decode_catalog_reads_native_settlements_or_kyiv_streets() {
    let decode = |text: &str, kyiv| decode_catalog(ValueRef::Text(text.as_bytes()), kyiv);
    let flat = decode(r#"{"streets":["b","a"]}"#, true)
        .expect("ok")
        .expect("flat");
    assert_eq!(flat[""].iter().collect::<Vec<_>>(), ["a", "b"]);
    assert_eq!(decode(r#"{"streets":["b","a"]}"#, false).expect("ok"), None);
    let native = decode(
        r#"{"streets":[],"address_catalog":{"c":["x"],"d":[]}}"#,
        false,
    )
    .expect("ok")
    .expect("native");
    assert_eq!(native.len(), 2);
    assert!(native["d"].is_empty());
    assert_eq!(
        decode(r#"{"address_catalog":["a",1]}"#, true).expect("ok"),
        None
    );
    assert_eq!(
        decode(r#"{"address_catalog":null,"streets":["a"]}"#, true).expect("ok"),
        None
    );
    assert_eq!(decode("[1]", true).expect("ok"), None);
    assert_eq!(
        decode("x", true).expect_err("json").class,
        "JSONDecodeError"
    );
    assert_eq!(
        decode_catalog(ValueRef::Integer(5), true)
            .expect_err("int")
            .class,
        "TypeError"
    );
}

fn catalog_db() -> Connection {
    let conn = Connection::open_in_memory().expect("memory");
    conn.execute_batch(
        r#"CREATE TABLE source_catalogs (source_id TEXT PRIMARY KEY, revision INTEGER NOT NULL UNIQUE,
         observed_at TEXT NOT NULL, content_hash TEXT NOT NULL, data BLOB NOT NULL);
         INSERT INTO source_catalogs VALUES ('s', 1, 't', 'h', '{"streets":["a"]}');"#,
    )
    .expect("schema");
    conn
}

#[test]
fn read_catalog_keeps_the_decoded_copy_while_revision_and_hash_are_unchanged() {
    let conn = catalog_db();
    let cache = CatalogCache::default();
    let kyiv = source("s", "kyiv");
    let first = read_catalog(&cache, &conn, &kyiv)
        .expect("ok")
        .expect("catalog");
    assert!(first[""].contains("a"));
    conn.execute(r#"UPDATE source_catalogs SET data='{"streets":["b"]}'"#, [])
        .expect("update");
    let cached = read_catalog(&cache, &conn, &kyiv)
        .expect("ok")
        .expect("catalog");
    assert!(std::sync::Arc::ptr_eq(&first, &cached));
    conn.execute("UPDATE source_catalogs SET revision=2", [])
        .expect("update");
    let fresh = read_catalog(&cache, &conn, &kyiv)
        .expect("ok")
        .expect("catalog");
    assert!(fresh[""].contains("b"));
    // Another region reads `address_catalog` only.
    assert_eq!(
        read_catalog(&cache, &conn, &source("s", "lviv")).expect("ok"),
        None
    );
    assert_eq!(cache.keys().len(), 1);
    conn.execute("DELETE FROM source_catalogs", [])
        .expect("delete");
    assert_eq!(read_catalog(&cache, &conn, &kyiv).expect("ok"), None);
}

fn compat(raw: Value) -> Result<Compat, PyError> {
    let conn = Connection::open_in_memory().expect("memory");
    for sql in address_db_rs::port::api::sql::SCHEMA {
        conn.execute(sql, []).expect("schema");
    }
    conn.execute(
        "INSERT INTO address_street_responses (id,source_id,settlement,street,content_hash,raw_json,fetched_at,
         last_checked_at,first_request_json,latest_request_json) VALUES (1,'s','','st','h',?,'t','t','{}','{}')",
        [raw],
    )
    .expect("response");
    conn.execute(
        "INSERT INTO address_street_heads (source_id,settlement,street,response_id) VALUES ('s','','st',1)",
        [],
    )
    .expect("head");
    let key = [text("s"), text(""), text("st"), text("1")];
    let projection = Row(vec![
        ("state_json".into(), text("{}")),
        ("last_checked_at".into(), text("t")),
    ]);
    telegram_compat(&conn, &key, Some(&projection), None)
}

#[test]
fn telegram_compat_keeps_the_suppliers_number_spelling() {
    let verified = |outage: Option<&str>| Compat {
        verified: true,
        outage_type: outage.map(str::to_string),
    };
    let raw = |house: &str| text(&format!(r#"{{"result": true, "data": {{"1": {house}}}}}"#));
    assert_eq!(
        compat(raw(r#"{"type": 1.00}"#)).expect("ok"),
        verified(Some("1.00"))
    );
    assert_eq!(
        compat(raw(r#"{"type": true}"#)).expect("ok"),
        verified(Some("true"))
    );
    assert_eq!(compat(raw(r#"{"type": [1]}"#)).expect("ok"), verified(None));
    assert_eq!(
        compat(raw(r#"{"type": NaN}"#)).expect("ok"),
        Compat::UNKNOWN
    );
    assert_eq!(compat(raw("5")).expect("ok"), Compat::UNKNOWN);
    assert_eq!(
        compat(text(r#"{"result": 1, "data": {}}"#)).expect("ok"),
        Compat::UNKNOWN
    );
    let bom = char::from_u32(0xfeff).expect("BOM");
    let utf16: Vec<u8> = format!(r#"{bom}{{"result": true, "data": {{"1": {{"type": 2}}}}}}"#)
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    assert_eq!(compat(Value::Blob(utf16)).expect("ok"), verified(Some("2")));
    assert_eq!(
        compat(Value::Blob(vec![0xff, 0xfe, 0])).expect("ok"),
        Compat::UNKNOWN
    );
    let deep = format!("{}{}", "[".repeat(3000), "]".repeat(3000));
    assert_eq!(
        compat(text(&deep)).expect_err("deep").class,
        "RecursionError"
    );
}

/// A lone surrogate, which CPython keeps in a `str`, changes nothing where the selected house's
/// type does not hold one (review of slice L3); where it does, the port raises `LoneSurrogate`,
/// which `bot_errors` passes unchanged. Expected values from CPython 3.13 (`bot_store_seam`).
#[test]
fn telegram_compat_reads_past_lone_surrogates() {
    let verified = |outage: &str| Compat {
        verified: true,
        outage_type: Some(outage.to_string()),
    };
    let elsewhere = r#"{"extra":"\uDFFF\uD800","result":true,"data":{"1":{"type":	1}}}"#;
    assert_eq!(compat(text(elsewhere)).expect("ok"), verified("1"));
    let raw = |house: &str| {
        text(&format!(
            r#"{{"result":true,"data":{{"1":{house},"\uD800":{{"type":"x"}}}}}}"#
        ))
    };
    assert_eq!(
        compat(raw(r#"{"type":"\\uD800"}"#)).expect("ok"),
        verified("\\uD800")
    );
    assert_eq!(
        compat(raw(r#"{"type":"\uD83D\uDE00"}"#)).expect("ok"),
        verified("\u{1F600}")
    );
    let error = compat(raw(r#"{"type":"a\uDC00"}"#)).expect_err("a lone surrogate");
    assert_eq!(error.class, LONE_SURROGATE);
    assert_eq!(
        compat(text(r#"{"result":true,"data":{"1":{"type":"\uD800"}}"#)).expect("ok"),
        Compat::UNKNOWN
    );
    let passed = bot_errors(BotError::Py(error.clone()));
    assert!(matches!(passed, BotError::Py(e) if e == error));
    // UTF-16 with surrogatepass: an unpaired code unit elsewhere, then in the type.
    let utf16 =
        |units: Vec<u16>| Value::Blob(units.into_iter().flat_map(u16::to_le_bytes).collect());
    let head: Vec<u16> =
        r#"{"result":true,"data":{"1":{"type":"5"},"x":""#.encode_utf16().collect();
    let tail: Vec<u16> = r#""}}"#.encode_utf16().collect();
    let other = [head.clone(), vec![0xDC00], tail.clone()].concat();
    assert_eq!(compat(utf16(other)).expect("ok"), verified("5"));
    let typed: Vec<u16> = r#"{"result":true,"data":{"1":{"type":""#.encode_utf16().collect();
    let typed = [typed, vec![0xD800], tail, vec![u16::from(b'}')]].concat();
    assert_eq!(
        compat(utf16(typed)).expect_err("lone").class,
        LONE_SURROGATE
    );
    // UTF-8 with surrogatepass (ED A0 80) in another field.
    let mut utf8 = br#"{"result":true,"data":{"1":{"type":"6"}},"y":""#.to_vec();
    utf8.extend([0xED, 0xA0, 0x80, b'"', b'}']);
    assert_eq!(compat(Value::Blob(utf8)).expect("ok"), verified("6"));
}

/// The mask keeps distinct surrogates distinct, takes a window neither the text nor the
/// building uses, and decodes raw units as `surrogatepass` does.
#[test]
fn surrogate_masks_are_distinct_and_unused() {
    let points = |s: &str| s.chars().map(u32::from).collect::<Vec<_>>();
    let window1 = char::from_u32(0x800).expect("char").to_string();
    let text = format!(r#"["\uD800","\uD801","\uD800\uDC00","\\uD800","{window1}"]"#);
    let masked = surrogates::mask(&points(&text), "\u{1000}").expect("a window");
    let value = py_json::loads(&masked.text).expect("json");
    let items = value.into_list().expect("a list");
    let strs: Vec<String> = items
        .iter()
        .map(|i| match i {
            py_json::PyJson::Str(s) => s.clone(),
            _ => String::new(),
        })
        .collect();
    assert!(masked.holds(&strs[0]) && masked.holds(&strs[1]) && strs[0] != strs[1]);
    assert_eq!(strs[2], "\u{10000}");
    assert!(!masked.holds(&strs[2]) && !masked.holds(&strs[3]) && !masked.holds(&strs[4]));
    // Windows 0 (ASCII), 1 (the text), 2 (the building) and 27 (surrogates) are never taken.
    assert_eq!(u32::from(strs[0].chars().next().expect("char")), 0x1800);
    assert_eq!(
        surrogates::mask(&points("[1]"), "").expect("text").base,
        None
    );
    let units = [0x41u8, 0, 0x00, 0xD8, 0x3D, 0xD8, 0x00, 0xDE];
    assert_eq!(
        surrogates::code_points(&units, "utf-16-le"),
        [0x41, 0xD800, 0x1F600]
    );
    let be = [0, 0, 0xFE, 0xFF, 0, 0, 0xDF, 0xFF];
    assert_eq!(surrogates::code_points(&be, "utf-32"), [0xDFFF]);
    let sig = [0xEF, 0xBB, 0xBF, b'a', 0xED, 0xBF, 0xBF];
    assert_eq!(surrogates::code_points(&sig, "utf-8-sig"), [0x61, 0xDFFF]);
}

#[test]
fn compat_dict_has_the_originals_key_order() {
    let unknown = Compat::UNKNOWN.to_py();
    let PyValue::Dict(map) = &unknown else {
        panic!("a dict")
    };
    assert_eq!(
        map.keys().collect::<Vec<_>>(),
        ["version", "verified", "outage_type"]
    );
}

#[test]
fn value_errors_table_contains_core_classes() {
    let table: BTreeSet<&str> = VALUE_ERRORS.split_whitespace().collect();
    for expected in ["ValueError", "ValidationError", "JSONDecodeError"] {
        assert!(table.contains(expected), "{expected}");
    }
    for handled in ["ClientDisabled", "AddressLimitReached"] {
        assert!(!table.contains(handled), "{handled} handled separately");
    }
}
