//! End-to-end Rust regression tests for delegated subscription creation under
//! `address_subscriptions_only=True` (F1) and unconfirmed reference houses in the picker /
//! building-state endpoints (F2).

use bot_api_rs::port;
use serde_json::{Value, json};

fn catalog_file() -> Value {
    json!([
        {
            "id": "dtek-kyiv",
            "name": "Київ",
            "provider": "ДТЕК",
            "region": "kyiv",
            "url": "https://example.invalid/dtek-kyiv",
            "adapter": "dtek",
            "enabled": true
        }
    ])
}

fn raw_houses(buildings: &[&str], group: &str) -> Value {
    let mut data = serde_json::Map::new();
    for b in buildings {
        data.insert(
            (*b).to_string(),
            json!({
                "type": "",
                "sub_type": "",
                "start_date": "",
                "end_date": "",
                "sub_type_reason": [group],
                "voluntarily": null,
                "cek": null
            }),
        );
    }
    json!({
        "result": true,
        "data": data,
        "showCurOutageParam": true,
        "showCurSchedule": true,
        "updateTimestamp": "07:32 20.11.2026"
    })
}

fn context() -> Value {
    json!({
        "preset": {
            "days": {"1": "Понеділок"},
            "days_mini": {"1": "Пн"},
            "sch_names": {"GPV1.1": "Черга 1.1", "GPV2.1": "Черга 2.1", "GPV5.1": "Черга 5.1"},
            "time_zone": {"1": ["01-02", "01:00", "02:00"]},
            "time_type": {"yes": "Світло є", "no": "Світла немає"},
            "data": {
                "GPV1.1": {"1": {"1": "yes", "2": "no"}},
                "GPV2.1": {"1": {"1": "yes", "2": "no"}},
                "GPV5.1": {"1": {"1": "yes", "2": "no"}}
            },
            "updateFact": "20.11.2026 06:50"
        },
        "fact": {
            "data": {
                "1795125600": {
                    "GPV1.1": {"1": "yes", "2": "no"},
                    "GPV2.1": {"1": "yes", "2": "no"},
                    "GPV5.1": {"1": "yes", "2": "no"}
                }
            },
            "update": "20.11.2026 06:50",
            "today": 1795125600
        },
        "messages": {},
        "flags": {"showCurOutage": true}
    })
}

fn caller(token: &str, interests: &str) -> Value {
    json!([format!("Bearer {token}"), "127.0.0.1", interests, false])
}

fn bot_token(result: &Value) -> String {
    result["steps"][0]["ok"]["token"]
        .as_str()
        .expect("integration token")
        .to_string()
}

fn parse_response_body(step: &Value) -> (u64, Value) {
    let status = step["response"].as_u64().expect("response status");
    let body = step["body"].as_str().expect("response body");
    (status, serde_json::from_str(body).expect("json body"))
}

#[test]
fn create_subscription_on_brand_new_street_and_street_with_existing_subscribers_succeeds_in_rust() {
    let street = "вул. Виговського Івана";
    // First obtain the deterministic integration token.
    let probe = port::script(json!({
        "settings": {"address_subscriptions_only": true},
        "catalog_file": catalog_file(),
        "clients": {},
        "steps": [
            ["integration", {
                "name": "Telegram-бот",
                "scopes": ["users:read", "users:write", "catalog:read", "states:read"],
                "allowed_sources": ["dtek-kyiv"],
                "max_watches": 100
            }]
        ]
    }))
    .expect("probe");
    let token = bot_token(&probe);
    let bot = caller(&token, "1");

    let run = port::script(json!({
        "settings": {"address_subscriptions_only": true},
        "catalog_file": catalog_file(),
        "clients": {
            "dtek-kyiv": {
                "catalog": {"": [street]},
                "raw": raw_houses(&["1", "6", "10"], "GPV2.1"),
                "context": context()
            }
        },
        "steps": [
            ["integration", {
                "name": "Telegram-бот",
                "scopes": ["users:read", "users:write", "catalog:read", "states:read"],
                "allowed_sources": ["dtek-kyiv"],
                "max_watches": 100
            }],
            ["catalog", "dtek-kyiv", {"": [street]}],
            ["put_user", bot, 123, {"first_name": "Anton"}],
            ["put_user", bot, 456, {"first_name": "Neighbor"}],
            // Brand-new street (0 existing subscribers): picker -> building_state -> create "1"
            ["buildings", bot, {"source_id": "dtek-kyiv", "settlement": "", "street": street, "q": "", "limit": 100, "offset": 0}],
            ["building_state", bot, {"source_id": "dtek-kyiv", "settlement": "", "street": street, "building": "1"}],
            ["create", bot, 123, {"source_id": "dtek-kyiv", "settlement": "", "street": street, "building": "1", "label": "Home"}],
            // Street WITH existing subscriber ("1"): second user adds "6" (exact prod repro!)
            ["create", bot, 456, {"source_id": "dtek-kyiv", "settlement": "", "street": street, "building": "6", "label": "Office"}],
            // Truly non-existent building "999" -> 404 building_not_found
            ["create", bot, 456, {"source_id": "dtek-kyiv", "settlement": "", "street": street, "building": "999"}],
            // Paused subscription for "10" -> 201 with enabled=false, state=null, collection_paused
            ["create", bot, 456, {"source_id": "dtek-kyiv", "settlement": "", "street": street, "building": "10", "enabled": false}]
        ]
    }))
    .expect("run");

    let steps = run["steps"].as_array().expect("steps");

    // Step 6: brand-new street creation -> 201 with full state & current data_status
    let (status1, sub1) = parse_response_body(&steps[6]);
    assert_eq!(status1, 201);
    assert_eq!(sub1["building"], "1");
    assert_eq!(sub1["enabled"], true);
    assert_eq!(sub1["monitoring_active"], true);
    assert!(sub1["address_id"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(sub1["state"]["lines"][0]["group"], "GPV2.1");
    assert_eq!(sub1["data_status"]["status"], "current");

    // Step 7: existing-subscriber street creation ("6") -> 201 with distinct address_id & state
    let (status2, sub2) = parse_response_body(&steps[7]);
    assert_eq!(status2, 201);
    assert_eq!(sub2["building"], "6");
    assert!(sub2["address_id"].as_str().is_some_and(|s| !s.is_empty()));
    assert_ne!(sub2["address_id"], sub1["address_id"]);
    assert_eq!(sub2["state"]["lines"][0]["group"], "GPV2.1");
    assert_eq!(sub2["data_status"]["status"], "current");

    // Step 8: truly missing building "999" -> 404 building_not_found
    assert_eq!(steps[8]["http"][0], 404);
    assert_eq!(steps[8]["http"][1]["code"], "building_not_found");

    // Step 9: paused subscription ("10") -> 201 without leaking projection
    let (status3, sub3) = parse_response_body(&steps[9]);
    assert_eq!(status3, 201);
    assert_eq!(sub3["enabled"], false);
    assert_eq!(sub3["monitoring_active"], false);
    assert!(sub3["state"].is_null());
    assert_eq!(sub3["data_status"]["reason_code"], "collection_paused");
}

#[test]
fn create_subscription_returns_503_on_provider_error_and_202_on_timeout_without_creating_rows() {
    let street = "вул. Виговського Івана";
    let probe = port::script(json!({
        "settings": {"address_subscriptions_only": true},
        "catalog_file": catalog_file(),
        "clients": {},
        "steps": [
            ["integration", {
                "name": "Telegram-бот",
                "scopes": ["users:read", "users:write", "catalog:read", "states:read"],
                "allowed_sources": ["dtek-kyiv"],
                "max_watches": 100
            }]
        ]
    }))
    .expect("probe");
    let token = bot_token(&probe);
    let bot = caller(&token, "");

    // 1. Provider FetchError -> 503 provider_unavailable with Retry-After: 30, 0 subscriptions created
    let fail_run = port::script(json!({
        "settings": {"address_subscriptions_only": true},
        "catalog_file": catalog_file(),
        "clients": {
            "dtek-kyiv": {
                "catalog": {"": [street]},
                "error": ["FetchError", "provider down"]
            }
        },
        "steps": [
            ["integration", {
                "name": "Telegram-бот",
                "scopes": ["users:read", "users:write", "catalog:read", "states:read"],
                "allowed_sources": ["dtek-kyiv"],
                "max_watches": 100
            }],
            ["catalog", "dtek-kyiv", {"": [street]}],
            ["put_user", bot, 123, {"first_name": "Anton"}],
            ["create", bot, 123, {"source_id": "dtek-kyiv", "settlement": "", "street": street, "building": "6"}],
            ["subs", bot, 123, 100, 0]
        ]
    }))
    .expect("fail_run");
    let steps = fail_run["steps"].as_array().expect("steps");
    assert_eq!(steps[3]["http"][0], 503);
    assert_eq!(steps[3]["http"][1]["code"], "provider_unavailable");
    assert_eq!(steps[3]["http"][2], json!([["Retry-After", "30"]]));
    let (_, subs_after_503) = parse_response_body(&steps[4]);
    assert_eq!(subs_after_503["total"], 0);

    // 2. Provider hang beyond live_wait -> 202 collection_pending, 0 subscriptions created
    let timeout_run = port::script(json!({
        "settings": {"address_subscriptions_only": true},
        "catalog_file": catalog_file(),
        "clients": {
            "dtek-kyiv": {
                "catalog": {"": [street]},
                "hang": true
            }
        },
        "live_wait": 0.05,
        "steps": [
            ["integration", {
                "name": "Telegram-бот",
                "scopes": ["users:read", "users:write", "catalog:read", "states:read"],
                "allowed_sources": ["dtek-kyiv"],
                "max_watches": 100
            }],
            ["catalog", "dtek-kyiv", {"": [street]}],
            ["put_user", bot, 123, {"first_name": "Anton"}],
            ["create", bot, 123, {"source_id": "dtek-kyiv", "settlement": "", "street": street, "building": "6"}],
            ["subs", bot, 123, 100, 0]
        ]
    }))
    .expect("timeout_run");
    let steps = timeout_run["steps"].as_array().expect("steps");
    let (status, pending) = parse_response_body(&steps[3]);
    assert_eq!(status, 202);
    assert_eq!(pending["code"], "collection_pending");
    let (_, subs_after_202) = parse_response_body(&steps[4]);
    assert_eq!(subs_after_202["total"], 0);
}

#[test]
fn f2_unconfirmed_reference_house_stays_unconfirmed_and_returns_404_not_503() {
    let street = "вул. Виговського Івана";
    let probe = port::script(json!({
        "settings": {"address_subscriptions_only": true, "group_lookup_enabled": true},
        "catalog_file": catalog_file(),
        "clients": {},
        "steps": [
            ["integration", {
                "name": "Telegram-бот",
                "scopes": ["users:read", "users:write", "catalog:read", "states:read"],
                "allowed_sources": ["dtek-kyiv"],
                "max_watches": 100
            }]
        ]
    }))
    .expect("probe");
    let token = bot_token(&probe);
    let bot = caller(&token, "");

    let run = port::script(json!({
        "settings": {"address_subscriptions_only": true, "group_lookup_enabled": true},
        "catalog_file": catalog_file(),
        "clients": {
            "dtek-kyiv": {
                "catalog": {"": [street]},
                "raw": raw_houses(&["1", "6"], "GPV2.1"),
                "context": context()
            }
        },
        "steps": [
            ["integration", {
                "name": "Telegram-бот",
                "scopes": ["users:read", "users:write", "catalog:read", "states:read"],
                "allowed_sources": ["dtek-kyiv"],
                "max_watches": 100
            }],
            ["catalog", "dtek-kyiv", {"": [street]}],
            ["sql", [
                "INSERT INTO address_group_lookup_cache (source_id,settlement,street,building,group_code,checked_at,expires_at,last_attempted_at,next_allowed_at) VALUES ('dtek-kyiv','','вул. Виговського Івана','8','GPV1.1','2026-11-20T07:00:00+00:00','2099-12-20T07:00:00+00:00','2026-11-20T07:00:00+00:00','2026-11-20T07:00:00+00:00')"
            ]],
            ["buildings", bot, {"source_id": "dtek-kyiv", "settlement": "", "street": street, "q": "", "limit": 100, "offset": 0}],
            ["building_state", bot, {"source_id": "dtek-kyiv", "settlement": "", "street": street, "building": "8"}]
        ]
    }))
    .expect("run");
    let steps = run["steps"].as_array().expect("steps");
    assert_eq!(steps[3]["ok"]["buildings"], json!(["1", "6", "8"]));
    assert_eq!(steps[3]["ok"]["unconfirmed_buildings"], json!(["8"]));
    assert_eq!(steps[4]["http"][0], 404);
    assert_eq!(steps[4]["http"][1]["code"], "building_not_found");
}
