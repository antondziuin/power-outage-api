//! Remote worker WebSocket endpoint (`/api/workers/v1/ws`) and Rust-core admin extension routes
//! (`/api/admin/proxy/hub*`, `/api/admin/workers*`).
//!
//! These routes live outside `fastapi-compat::table::ROUTES` so the 192 original FastAPI routes
//! and `/openapi.json` snapshot stay byte-identical while admin endpoints still pass through the
//! full `AdminGate`, CSRF check, `BodyLimitMiddleware`, and `edge::finish_answer`.

use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use base64::Engine;
use hyper_util::rt::TokioIo;
use proxy_hub_rs::{ProxyHubConfig, ProxyHubMode, save_proxyhub_settings};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};
use worker_coordinator::AuthDecision;
use worker_protocol::{MAX_WS_FRAME_BYTES, MAX_WS_MESSAGE_BYTES, WorkerLimitsOverride};

use crate::core::Core;
use crate::edge;

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const PRIVATE_HEADERS: [(&str, &str); 3] = [
    ("cache-control", "private, no-store"),
    ("x-frame-options", "DENY"),
    ("content-security-policy", "frame-ancestors 'none'"),
];

fn ws_json_error(status: StatusCode, detail: &str, retry_after: Option<u64>) -> Response {
    let body = serde_json::to_vec(&json!({ "detail": detail })).unwrap_or_default();
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if let Some(sec) = retry_after
        && let Ok(val) = HeaderValue::from_str(&sec.to_string())
    {
        headers.insert(header::RETRY_AFTER, val);
    }
    response
}

fn bearer_token(request: &Request) -> Option<&str> {
    let raw = request
        .headers()
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    let mut parts = raw.splitn(2, char::is_whitespace);
    let scheme = parts.next()?;
    let token = parts.next()?.trim();
    if scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() {
        Some(token)
    } else {
        None
    }
}

fn has_upgrade_websocket(request: &Request) -> bool {
    let upgrade_ok = request
        .headers()
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let conn_ok = request
        .headers()
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| {
            v.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("upgrade"))
        });
    let ver_ok = request
        .headers()
        .get("sec-websocket-version")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim() == "13");
    upgrade_ok && conn_ok && ver_ok
}

fn ws_accept_key(key: &str) -> String {
    let mut sha = Sha1::new();
    sha.update(key.trim().as_bytes());
    sha.update(WS_GUID.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(sha.finalize())
}

/// Handles `GET /api/workers/v1/ws` directly before `AdminGate` / `edge::finish_answer`.
pub async fn handle_ws(core: Arc<Core>, request: Request) -> Response {
    let Some(state) = core.state.as_ref() else {
        return ws_json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "core state unavailable",
            None,
        );
    };
    let coordinator = Arc::clone(&state.module.worker_coordinator);
    if !coordinator.is_enabled() {
        return ws_json_error(StatusCode::NOT_FOUND, "Not found", None);
    }
    if request.method() != axum::http::Method::GET {
        return ws_json_error(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed", None);
    }
    let (client_ip, _) =
        edge::forwarded_for_peer(request.headers(), edge::peer_ip(request.extensions()));
    let identity = match coordinator
        .auth()
        .verify(&client_ip, bearer_token(&request))
    {
        AuthDecision::Allowed(id) => id,
        AuthDecision::Unauthorized => {
            return ws_json_error(StatusCode::UNAUTHORIZED, "Unauthorized", None);
        }
        AuthDecision::Forbidden => {
            return ws_json_error(StatusCode::FORBIDDEN, "Forbidden", None);
        }
        AuthDecision::RateLimited { retry_after_secs } => {
            return ws_json_error(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many authentication failures",
                Some(retry_after_secs),
            );
        }
    };

    if !has_upgrade_websocket(&request) {
        return ws_json_error(
            StatusCode::BAD_REQUEST,
            "Expected WebSocket upgrade headers",
            None,
        );
    }
    let Some(key) = request
        .headers()
        .get("sec-websocket-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(ToString::to_string)
    else {
        return ws_json_error(StatusCode::BAD_REQUEST, "Missing Sec-WebSocket-Key", None);
    };

    let accept = ws_accept_key(&key);
    let on_upgrade = hyper::upgrade::on(request);
    let peer_ip = client_ip;
    tokio::spawn(async move {
        match on_upgrade.await {
            Ok(upgraded) => {
                let mut ws_cfg = WebSocketConfig::default();
                ws_cfg.max_message_size = Some(MAX_WS_MESSAGE_BYTES);
                ws_cfg.max_frame_size = Some(MAX_WS_FRAME_BYTES);
                let ws = WebSocketStream::from_raw_socket(
                    TokioIo::new(upgraded),
                    Role::Server,
                    Some(ws_cfg),
                )
                .await;
                coordinator.handle_connection(ws, identity, peer_ip).await;
            }
            Err(err) => {
                log_facade::warn!(target: "dtek.workers", "ws upgrade failed for {peer_ip}: {err}");
            }
        }
    });

    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let headers = response.headers_mut();
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    if let Ok(val) = HeaderValue::from_str(&accept) {
        headers.insert("sec-websocket-accept", val);
    }
    response
}

fn json_answer(status: u16, payload: &Value) -> starlette_compat::Response {
    let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    starlette_compat::response::response(status, body, &PRIVATE_HEADERS, Some("application/json"))
        .unwrap_or_else(|_| starlette_compat::Response {
            status,
            headers: starlette_compat::RawHeaders::default(),
            body: Vec::new(),
        })
}

/// Handles Rust-core admin extension routes (`/api/admin/proxy/hub*`, `/api/admin/workers*`)
/// after `AdminGate`, CSRF, and `BodyLimitMiddleware`.
pub async fn handle_admin(
    core: &Core,
    method: &str,
    path: &str,
    body: &[u8],
) -> Option<starlette_compat::Response> {
    let state = core.state.as_ref()?;
    let module = &state.module;

    // 1. ProxyHub admin routes
    if path == "/api/admin/proxy/hub" {
        return Some(match method {
            "GET" => {
                let required = module.service.settings().provider_proxy_required;
                let data = module
                    .proxy_hub
                    .status_json(required, module.legacy_proxy_pool_enabled)
                    .await;
                json_answer(200, &data)
            }
            "PUT" => {
                let required = module.service.settings().provider_proxy_required;
                if required {
                    return Some(json_answer(
                        409,
                        &json!({
                            "detail": "Налаштування ProxyHub зафіксовані у конфігурації служби (POWER_PROVIDER_PROXY_REQUIRED=1)"
                        }),
                    ));
                }
                let Ok(updates) = serde_json::from_slice::<Value>(body) else {
                    return Some(json_answer(
                        422,
                        &json!({ "detail": "Некоректні параметри ProxyHub" }),
                    ));
                };
                let Some(obj) = updates.as_object() else {
                    return Some(json_answer(
                        422,
                        &json!({ "detail": "Очікувався JSON-об'єкт" }),
                    ));
                };
                let mut cfg: ProxyHubConfig = module.proxy_hub.config();
                if let Some(v) = obj.get("enabled").and_then(Value::as_bool) {
                    cfg.enabled = v;
                }
                if let Some(v) = obj.get("mode").and_then(Value::as_str) {
                    cfg.mode = ProxyHubMode::parse(v);
                }
                if let Some(v) = obj.get("base_url").and_then(Value::as_str) {
                    let trimmed = v.trim();
                    if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
                        return Some(json_answer(
                            422,
                            &json!({ "detail": "base_url має починатися з http:// або https://" }),
                        ));
                    }
                    cfg.base_url = trimmed.to_string();
                }
                if let Some(v) = obj.get("api_key").and_then(Value::as_str) {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        cfg.api_key = trimmed.to_string();
                    }
                }
                if obj.get("clear_api_key").and_then(Value::as_bool) == Some(true) {
                    cfg.api_key.clear();
                }
                if let Some(arr) = obj.get("countries").and_then(Value::as_array) {
                    cfg.countries = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect();
                } else if let Some(csv) = obj.get("countries").and_then(Value::as_str) {
                    cfg.countries = ProxyHubConfig::parse_csv(csv);
                }
                if let Some(v) = obj.get("allow_any_country").and_then(Value::as_bool) {
                    cfg.allow_any_country = v;
                }
                if let Some(arr) = obj.get("protocols").and_then(Value::as_array) {
                    cfg.protocols = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect();
                } else if let Some(csv) = obj.get("protocols").and_then(Value::as_str) {
                    cfg.protocols = ProxyHubConfig::parse_csv(csv);
                }
                if let Some(v) = obj.get("anonymity").and_then(Value::as_str) {
                    cfg.anonymity = v.to_string();
                }
                if let Some(v) = obj.get("require_https").and_then(Value::as_bool) {
                    cfg.require_https = v;
                }
                if let Some(v) = obj.get("timeout_ms").and_then(Value::as_u64) {
                    cfg.timeout_ms = v;
                }
                if let Some(v) = obj.get("max_retries").and_then(Value::as_u64) {
                    cfg.max_retries = v as usize;
                }
                if let Some(v) = obj.get("sticky_ttl_secs").and_then(Value::as_u64) {
                    cfg.sticky_ttl_secs = v;
                }
                let db_path = module.settings.db_path.clone();
                let updated_at = core
                    .clock
                    .date()
                    .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string());
                let saved = match state
                    .wiring
                    .pool()
                    .run(move || save_proxyhub_settings(Path::new(&db_path), &cfg, &updated_at))
                    .await
                {
                    Ok(Ok(c)) => c,
                    Ok(Err(e)) => {
                        return Some(json_answer(500, &json!({ "detail": e })));
                    }
                    Err(e) => {
                        return Some(json_answer(500, &json!({ "detail": e.to_string() })));
                    }
                };
                module.proxy_hub.set_config(saved);
                if module.proxy_hub.is_active() {
                    module.proxy_hub.start_reporter();
                    http_client_rs::port::api::set_active_proxyhub(Some(Arc::clone(
                        &module.proxy_hub,
                    )));
                } else {
                    http_client_rs::port::api::set_active_proxyhub(None);
                }
                let data = module
                    .proxy_hub
                    .status_json(false, module.legacy_proxy_pool_enabled)
                    .await;
                json_answer(200, &data)
            }
            _ => json_answer(405, &json!({ "detail": "Method Not Allowed" })),
        });
    }

    if path == "/api/admin/proxy/hub/check" {
        return Some(match method {
            "POST" => {
                let res = module.proxy_hub.check().await;
                let payload = serde_json::to_value(&res).unwrap_or_else(|_| json!({ "ok": false }));
                json_answer(200, &payload)
            }
            _ => json_answer(405, &json!({ "detail": "Method Not Allowed" })),
        });
    }

    // 2. Remote workers admin routes
    if path == "/api/admin/workers" {
        return Some(match method {
            "GET" => {
                let local_running = module.service.browsers.is_running().await;
                let mut data = module.worker_coordinator.status_json(local_running);
                if let Some(status) = proxy_hub_rs::mobile::status().await {
                    data["mobile"] = status;
                }
                json_answer(200, &data)
            }
            _ => json_answer(405, &json!({ "detail": "Method Not Allowed" })),
        });
    }

    if path == "/api/admin/workers/mobile" {
        if method != "POST" {
            return Some(json_answer(405, &json!({ "detail": "Method Not Allowed" })));
        }
        let status = proxy_hub_rs::mobile::manage(body).await;
        return Some(match status {
            200 => json_answer(200, &json!({"ok":true})),
            422 => json_answer(
                422,
                &json!({"detail":"Перевірте код, назву та дію для телефона"}),
            ),
            409 => json_answer(
                409,
                &json!({"detail":"Стан телефона змінився. Оновіть список"}),
            ),
            _ => json_answer(
                503,
                &json!({"detail":"Служба телефонів недоступна. Перевірте стан перед повтором"}),
            ),
        });
    }

    if let Some(rest) = path.strip_prefix("/api/admin/workers/")
        && let Some(worker_id) = rest.strip_suffix("/state")
        && !worker_id.is_empty()
        && !worker_id.contains('/')
    {
        return Some(match method {
            "POST" => {
                let Ok(val) = serde_json::from_slice::<Value>(body) else {
                    return Some(json_answer(
                        422,
                        &json!({ "detail": "Некоректний JSON тіла запиту" }),
                    ));
                };
                let paused = val.get("paused").and_then(Value::as_bool);
                let recycle_browser = val
                    .get("recycle_browser")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let limits: Option<WorkerLimitsOverride> = val
                    .get("limits")
                    .and_then(|v| serde_json::from_value(v.clone()).ok());
                match module.worker_coordinator.control_worker(
                    worker_id,
                    paused,
                    limits,
                    recycle_browser,
                ) {
                    Ok(res) => json_answer(200, &res),
                    Err(e) => json_answer(404, &json!({ "detail": e })),
                }
            }
            _ => json_answer(405, &json!({ "detail": "Method Not Allowed" })),
        });
    }

    None
}
