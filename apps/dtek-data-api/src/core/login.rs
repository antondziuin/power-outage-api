//! `POST /api/admin/login` and `POST /api/admin/logout` (app/admin.py:597-650; routes plan slice
//! R1, ADR-033 D7) over the core's one `AdminAuth` (admin-auth-rs's writer, slice L2), which the
//! admin gate shares ([`crate::edge::Gate::with_auth`]): the login lockout, the sessions it
//! issues and the revocations of a logout are the gate's at once, and `admin_sessions.json` has
//! one writer.
//!
//! In front of the route, as in the original: `RequestSecurity`'s login bucket (30 a minute per
//! client) and `AdminGate`'s login lockout (the gate, before any byte of the body is read), then
//! `BodyLimitMiddleware` (8 KiB) and the router (`crate::core::front::route`). Here: FastAPI's
//! body validation of `LoginRequest` (request-models; main.py's 422), then the endpoint.

use admin_auth_rs::port::api::{
    AdminAuth, COOKIE_NAME, CROSS_SITE, Denial, Kind, RequestHead, SESSION_TTL, client_key,
    is_cross_site, is_https,
};
use axum::extract::Request;
use axum::response::Response;
use fastapi_compat::body::{
    BodyValue, ParseError, Payload, body_value, model_input, parse, undecodable,
};
use fastapi_compat::cookie::{Cookie, delete_cookie, set_cookie};
use fastapi_compat::errors::validation_answer;
use fastapi_compat::serialize::{DICT_ANY, ResponseModel, endpoint_response};
use fastapi_compat::{BodyParam, HttpException, RouteClass};
use indexmap::IndexMap;
use py_value::PyValue;
use request_models::admin::LoginRequest;
use request_models::{ErrorDetail, Loc, Model};
use starlette_compat::RawHeaders;

use super::residue::internal;
use super::surrogate::Reread;
use crate::edge::{self, Clock, Gate};

/// What the endpoint gives back: Starlette's response, the exception line of main.py's 500, or
/// a request the core cannot answer as the original would (not ported).
enum Outcome {
    Answer(starlette_compat::Response),
    Unhandled(String),
    NotPorted,
}

fn exception(status: u16, detail: &str) -> Outcome {
    match HttpException::text(status, detail).response() {
        Ok(answer) => Outcome::Answer(answer),
        Err(e) => Outcome::Unhandled(e.exception_line()),
    }
}

/// A `dict[str, Any]` result with the endpoint's headers after FastAPI's own.
fn result(content: Vec<(&str, PyValue)>, injected: &RawHeaders) -> Outcome {
    let content: IndexMap<String, PyValue> = content
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    let content = PyValue::Dict(content);
    match endpoint_response(
        ResponseModel::Model(&DICT_ANY),
        RouteClass::Api,
        200,
        &content,
        injected,
    ) {
        Ok(answer) => Outcome::Answer(answer),
        Err(e) => Outcome::Unhandled(e.exception_line()),
    }
}

/// `_expires_at(expires)`: `iso(datetime.fromtimestamp(expires, tz=timezone.utc))`.
fn expires_at(expires: i64) -> Result<String, String> {
    jiff::Timestamp::from_second(expires)
        .map(db_rs::port::api::iso)
        .map_err(|_| format!("OverflowError: timestamp {expires} out of range"))
}

/// The response's `Cache-Control: no-store` (`response.headers[...] = ...`).
fn no_store() -> RawHeaders {
    let mut headers = RawHeaders::new();
    headers.set("Cache-Control", "no-store");
    headers
}

/// FastAPI's validation of the `body: LoginRequest` parameter: the body parsed by its content
/// type, then the model under `["body"]`. `Err` is the answer (main.py's 422, the 400 of a body
/// `json.loads` cannot read) or not ported (a lone surrogate the core cannot carry: one that
/// `json.loads` keeps in the value, whose 422 would show it; one it drops with a repeated key is
/// validated as any body, [`super::surrogate`]).
fn login_body(
    head: &RequestHead,
    body: Vec<u8>,
    route_path: &str,
) -> Result<LoginRequest, Outcome> {
    let invalid =
        |errors: &[ErrorDetail]| match validation_answer(RouteClass::Api, route_path, errors) {
            Ok(answer) => Outcome::Answer(answer),
            Err(e) => Outcome::Unhandled(e.exception_line()),
        };
    let body_bytes = body.clone();
    let payload = match parse(&head.headers, body) {
        Ok(payload) => payload,
        Err(ParseError::LoneSurrogate) => match super::surrogate::reread(&body_bytes) {
            Reread::Value(value) => Payload::Json(value),
            Reread::Undecodable => return Err(Outcome::Answer(undecodable())),
            Reread::Invalid(errors) => return Err(invalid(&errors)),
            Reread::Parses | Reread::NotPorted => return Err(Outcome::NotPorted),
        },
        Err(ParseError::Undecodable) => return Err(Outcome::Answer(undecodable())),
        Err(error) => return Err(invalid(&error.detail().into_iter().collect::<Vec<_>>())),
    };
    let value = body_value(payload, BodyParam::Required).map_err(|e| invalid(&[e]))?;
    let value = value.unwrap_or(BodyValue::Json(PyValue::Null));
    let input = model_input(&value).map_err(|e| invalid(&[e]))?;
    LoginRequest::validate_body(input, &[Loc::Key("body".into())])
        .map_err(|errors| invalid(&errors))
}

/// `login(body, request, response)` (app/admin.py:607-634).
fn login(gate: &Gate, clock: Clock, head: &RequestHead, body: LoginRequest) -> Outcome {
    let auth: &AdminAuth = gate.auth();
    if !auth.configured() {
        return exception(503, "Пароль адміністратора не налаштовано");
    }
    let client = client_key(head.client.as_deref());
    if let Some(wait) = auth.retry_after(Kind::Login, &client) {
        // A response returned by the endpoint: FastAPI sends it as it is.
        return Outcome::Answer(Denial::TooManyAttempts(wait).response());
    }
    if !auth.check_password(body.password.as_bytes()) {
        let failure = auth.record_failure(Kind::Login, &client);
        gate.log_failure(&failure);
        return exception(401, "Неправильний пароль");
    }
    auth.reset_failures(Kind::Login, &client);
    let (token, expires) = match auth.issue() {
        Ok(issued) => issued,
        Err(e) => return Outcome::Unhandled(e),
    };
    let expires_at = match expires_at(expires) {
        Ok(text) => text,
        Err(e) => return Outcome::Unhandled(e),
    };
    let mut headers = no_store();
    let cookie = Cookie {
        max_age: Some(SESSION_TTL),
        httponly: true,
        secure: is_https(head),
        ..Cookie::new(COOKIE_NAME, &token)
    };
    if let Err(e) = set_cookie(&mut headers, &cookie, clock.now()) {
        return Outcome::Unhandled(format!("{}: {e:?}", e.class()));
    }
    gate.log(edge::INFO, &format!("Вхід в адмінку з {client}"));
    let content = vec![
        ("authenticated", PyValue::Bool(true)),
        ("expires_at", PyValue::Str(expires_at)),
    ];
    result(content, &headers)
}

/// Starts `logout(request, response)` (app/admin.py:636-648): rejects cross-site requests up
/// front, then offloads session revocation and `admin_sessions.json` persistence onto the
/// blocking pool so Tokio worker threads never block on disk I/O.
fn start_logout(
    request: &Request,
    context: &std::sync::Arc<edge::Context>,
    head: &RequestHead,
) -> Result<
    impl std::future::Future<Output = Result<Option<(String, String)>, tokio::task::JoinError>>
    + Send
    + 'static,
    Outcome,
> {
    if is_cross_site(head) {
        return Err(exception(403, CROSS_SITE));
    }
    let cookie = head.cookie(COOKIE_NAME);
    let context = std::sync::Arc::clone(context);
    Ok(crate::core::blocking(request, move || {
        context
            .gate
            .as_ref()
            .and_then(|gate| gate.auth().revoke_and_save(cookie.as_deref()).1)
            .map(|failed| (failed.log_message(), failed.error))
    }))
}

/// Finishes `logout` after the blocking save completes: logs any save failure as the original
/// logs it (keeping the 200 answer) and deletes the session cookie.
fn finish_logout(clock: Clock, head: &RequestHead, failed: Option<(String, String)>) -> Outcome {
    if let Some((message, error)) = failed {
        super::logging::exception(admin_auth_rs::port::api::LOGGER, &message, &error);
    }
    let mut headers = no_store();
    let cookie = Cookie {
        httponly: true,
        secure: is_https(head),
        ..Cookie::new(COOKIE_NAME, "")
    };
    if let Err(e) = delete_cookie(&mut headers, &cookie, clock.now()) {
        return Outcome::Unhandled(format!("{}: {e:?}", e.class()));
    }
    result(vec![("authenticated", PyValue::Bool(false))], &headers)
}

/// Login (`login`) or logout, for an admitted, routed request of core mode whose body
/// `front::route` has read.
pub async fn answer(login_route: bool, clock: Clock, request: Request) -> Response {
    let route_path = edge::route_path(&request).unwrap_or_default();
    let context = edge::admitted(&request).map(|admitted| std::sync::Arc::clone(&admitted.context));
    let head = edge::gated(&request).map(|gated| std::sync::Arc::clone(&gated.head));
    let (Some(context), Some(head)) = (context, head) else {
        return crate::core::unproxied(request).await;
    };
    let Some(gate) = context.gate.as_ref() else {
        return crate::core::unproxied(request).await;
    };
    let outcome = if login_route {
        let (parts, body) = request.into_parts();
        let body = match axum::body::to_bytes(body, usize::MAX).await {
            Ok(body) => body.to_vec(),
            Err(e) => {
                let request = Request::from_parts(parts, axum::body::Body::empty());
                return internal(request, &route_path, &format!("OSError: {e}"));
            }
        };
        let request = Request::from_parts(parts, axum::body::Body::empty());
        let outcome = match login_body(&head, body, &route_path) {
            Ok(body) => login(gate, clock, &head, body),
            Err(outcome) => outcome,
        };
        return finish(request, outcome, route_path).await;
    } else {
        match start_logout(&request, &context, &head) {
            Ok(job) => match job.await {
                Ok(failed) => finish_logout(clock, &head, failed),
                Err(e) => Outcome::Unhandled(format!("RuntimeError: {e}")),
            },
            Err(outcome) => outcome,
        }
    };
    finish(request, outcome, route_path).await
}

async fn finish(request: Request, outcome: Outcome, route_path: String) -> Response {
    match outcome {
        Outcome::Answer(answer) => edge::answer(request, answer, route_path).await,
        Outcome::Unhandled(exception) => internal(request, &route_path, &exception),
        Outcome::NotPorted => crate::core::unproxied(request).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head() -> RequestHead {
        RequestHead {
            method: "POST".into(),
            path: "/api/admin/login".into(),
            root_path: String::new(),
            query: Vec::new(),
            scheme: "http".into(),
            client: Some("127.0.0.1".into()),
            headers: vec![(b"content-type".to_vec(), b"application/json".to_vec())],
        }
    }

    /// The answer `login_body` gives `data`: its status and body, or `None` where the core
    /// does not port the request.
    fn answer_of(data: &[u8]) -> Option<(u16, String)> {
        match login_body(&head(), data.to_vec(), "/api/admin/login") {
            Ok(_) => Some((200, String::new())),
            Err(Outcome::Answer(answer)) => Some((
                answer.status,
                String::from_utf8_lossy(&answer.body).into_owned(),
            )),
            Err(Outcome::Unhandled(line)) => panic!("{line}"),
            Err(Outcome::NotPorted) => None,
        }
    }

    /// CPython raises "Extra data" before anyone sees the lone surrogate in the value, so the
    /// original answers `json_invalid` (main.py's 422) at the trailing text (ADR-033 R2 note (5);
    /// not ported before py-value's fix). A body whose value holds the surrogate stays not
    /// ported: the Api class's 422 carries the error detail, which names the input.
    #[test]
    fn a_lone_surrogate_before_trailing_text_is_json_invalid() {
        let (status, body) = answer_of(br#"{"password": "\ud800"} x"#).expect("answered");
        assert_eq!(status, 422);
        assert!(
            body.contains(r#""type": "json_invalid", "loc": ["body", 23]"#),
            "{body}"
        );
        let (status, body) = answer_of(br#"["\udc00"]]"#).expect("answered");
        assert_eq!(status, 422);
        assert!(body.contains(r#""loc": ["body", 10]"#), "{body}");
        assert_eq!(answer_of(br#"{"password": "\ud800"}"#), None);
        assert_eq!(answer_of(br#"{"password": "\ud800"}  "#), None);
        assert_eq!(
            answer_of(b"{\"password\": \"x\"}"),
            Some((200, String::new()))
        );
    }

    /// `json.loads` keeps the last value of a repeated key, so a lone surrogate in an earlier
    /// one never reaches validation (R3 review); a body nested past `BODY_JSON_DEPTH` after a
    /// surrogate is the 400 of the original's `RecursionError`.
    #[test]
    fn a_surrogate_json_loads_drops_is_not_validated() {
        assert_eq!(
            answer_of(br#"{"password": "\ud800", "password": "x"}"#),
            Some((200, String::new()))
        );
        assert_eq!(
            answer_of(b"{\"password\": \"\xed\xa0\x80\", \"password\": \"x\"}"),
            Some((200, String::new()))
        );
        assert_eq!(
            answer_of(br#"{"password": "x", "password": "\ud800"}"#),
            None
        );
        let depth = fastapi_compat::body::BODY_JSON_DEPTH;
        let mut deep = br#"["\ud800", "#.to_vec();
        deep.extend(std::iter::repeat_n(b'[', depth));
        deep.extend(std::iter::repeat_n(b']', depth + 1));
        assert_eq!(answer_of(&deep).map(|(status, _)| status), Some(400));
    }

    #[tokio::test]
    async fn logout_offloads_revoke_and_save_and_clears_cookie() {
        let dir = std::env::temp_dir().join(format!("dtek-login-logout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch");
        let sessions_path = dir.join("admin_sessions.json");
        let clock = Clock::from_test_now(Some("2026-11-20T10:00:00+02:00")).expect("clock");
        let wall: admin_auth_rs::port::api::Clock = std::sync::Arc::new(move || clock.now());
        let random: admin_auth_rs::port::api::Random = std::sync::Arc::new(|n| Ok(vec![0x42u8; n]));
        let (auth, _) = AdminAuth::open(
            Some("test-password-12345"),
            None,
            Some(&sessions_path),
            wall,
            random,
        )
        .expect("auth");
        let (token, _) = auth.issue().expect("token");
        assert!(auth.session(Some(&token)).is_some());
        let auth = std::sync::Arc::new(auth);
        let limiters = std::sync::Arc::new(
            request_security_rs::port::api::Limiters::new(
                120,
                request_security_rs::port::api::monotonic_clock(),
            )
            .expect("limiters"),
        );
        let gate = Gate::with_auth(std::sync::Arc::clone(&auth), limiters, clock);
        let context = std::sync::Arc::new(edge::Context {
            web: dir.clone(),
            mcp_host: String::new(),
            telegram_bot_username: String::new(),
            icons: None,
            clock,
            gate: Some(gate),
            public_data: None,
            admin_data: None,
            admin_address_data: None,
            tally: edge::Tally::default(),
        });
        let head = std::sync::Arc::new(RequestHead {
            method: "POST".into(),
            path: "/api/admin/logout".into(),
            root_path: String::new(),
            query: Vec::new(),
            scheme: "https".into(),
            client: Some("203.0.113.5".into()),
            headers: vec![
                (b"host".to_vec(), b"power.test".to_vec()),
                (b"origin".to_vec(), b"https://power.test".to_vec()),
                (
                    b"cookie".to_vec(),
                    format!("{COOKIE_NAME}={token}").into_bytes(),
                ),
            ],
        });
        let mut request = Request::builder()
            .method("POST")
            .uri("/api/admin/logout")
            .body(axum::body::Body::empty())
            .expect("request");
        request.extensions_mut().insert(edge::Admitted {
            original: crate::original::Original::detached(),
            context,
        });
        request.extensions_mut().insert(edge::Gated {
            decision: admin_auth_rs::port::api::Decision::Admitted(
                admin_auth_rs::port::api::Method::Cookie,
            ),
            head,
        });

        let response = answer(false, clock, request).await;
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let saved = std::fs::read_to_string(&sessions_path).expect("sessions saved");
        assert!(saved.contains("\"revoked\""), "{saved}");
        assert!(auth.session(Some(&token)).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
