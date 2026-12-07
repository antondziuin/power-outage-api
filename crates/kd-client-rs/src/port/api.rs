//! The Kyiv Digital HTTP API client (`app/kd_client.py`, GLOSSARY: KD / Kyiv Digital) over the
//! [`KdHttp`] trait: the requests the original builds, what it does with each response (token
//! rotation, the 423 CAPTCHA, error texts) and its errors. The network (TLS, proxies, URL and
//! query encoding of the request) is the trait implementer's, as it is httpx's in the original.

use indexmap::IndexMap;
use py_httpx::Headers;
use py_value::{PyError, PyValue};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

/// `X-Client-Version` and the `User-Agent` version.
pub const APP_VERSION_NAME: &str = "3.21.4";
pub const X_CLIENT_AUTH: &str = "ea616729cad76840f183bbc3e55db9885e57c7483488f227703dc8a1f26e9a1c";
/// `AuthType.SMS` of the app.
pub const AUTH_SMS: i64 = 0;
pub const RECAPTCHA_TOKEN_MAX_LENGTH: usize = 16384;
/// `DEVICE_PROFILE`, in its order.
pub const DEVICE_PROFILE: [(&str, &str); 6] = [
    ("platform", "0"),
    ("os_ver", "14"),
    ("app_ver", APP_VERSION_NAME),
    ("name", "pixel6"),
    ("screen_width", "1080"),
    ("screen_height", "2400"),
];
/// The `ValueError` text of a refused CAPTCHA proof.
pub const INVALID_CAPTCHA: &str = "Некоректний CAPTCHA-токен";
const LOG: &str = "dtek.kd_client";

fn text(s: &str) -> PyValue {
    PyValue::Str(s.to_string())
}

/// `device_map(fcm_token, uuid)`: the `device` field of a login (`DEVICE_PROFILE`, `uuid`, and
/// `fcm_token` when it is not empty).
pub fn device_map(fcm_token: Option<&str>, uuid: &str) -> IndexMap<String, PyValue> {
    let mut out: IndexMap<String, PyValue> = DEVICE_PROFILE
        .iter()
        .map(|(k, v)| (k.to_string(), text(v)))
        .collect();
    out.insert("uuid".into(), text(uuid));
    if let Some(token) = fcm_token.filter(|t| !t.is_empty()) {
        out.insert("fcm_token".into(), text(token));
    }
    out
}

/// The anchors of a CA bundle as `SSLContext.load_verify_locations(cafile=...)` loads them: every
/// `CERTIFICATE` section (other sections skipped, duplicates once), all or nothing. `Err` is why
/// OpenSSL refuses the file (unreadable, a malformed section, a section that is no certificate,
/// no certificate at all).
pub fn ca_anchors(
    ca_bundle: &str,
) -> Result<Vec<rustls_pki_types::CertificateDer<'static>>, String> {
    use rustls_pki_types::pem::{self, SectionKind};
    let data = std::fs::read(ca_bundle).map_err(|e| e.to_string())?;
    let mut reader = std::io::BufReader::new(data.as_slice());
    let mut found: Vec<rustls_pki_types::CertificateDer<'static>> = Vec::new();
    while let Some((kind, der)) = pem::from_buf(&mut reader).map_err(|e| format!("{e:?}"))? {
        if kind == SectionKind::Certificate && !found.iter().any(|c| c.as_ref() == der) {
            let cert = rustls_pki_types::CertificateDer::from(der);
            RootCertStore::empty()
                .add(cert.clone())
                .map_err(|e| e.to_string())?;
            found.push(cert);
        }
    }
    if found.is_empty() {
        return Err("no certificate or crl found".into());
    }
    Ok(found)
}

/// `build_tls_context(ca_bundle)`: `ssl.create_default_context()` (the system's trust store) plus
/// the anchors of `ca_bundle` when it is not empty; a bundle that cannot be loaded logs the
/// original's warning and is left out.
pub fn build_tls_context(ca_bundle: &str) -> std::io::Result<Arc<ClientConfig>> {
    if ca_bundle.is_empty() {
        return google_fcm::default_tls_config();
    }
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(google_fcm::native_root_certs().iter().cloned());
    match ca_anchors(ca_bundle) {
        Ok(anchors) => {
            roots.add_parsable_certificates(anchors);
        }
        Err(_) => log::warn!(
            target: LOG,
            "KD_CA_BUNDLE: файл {ca_bundle} не знайдено, працюємо без нього"
        ),
    }
    google_fcm::tls_config(roots)
}

/// The state the original keeps on the client and its owner (KdService) sets: `token`, `uuid`,
/// `user_id` (`None` is [`PyValue::Null`]; any other value is shown with `str()`).
#[derive(Clone, Debug)]
pub struct Session {
    pub token: String,
    pub uuid: String,
    pub user_id: PyValue,
}

impl Default for Session {
    fn default() -> Self {
        Session {
            token: String::new(),
            uuid: String::new(),
            user_id: PyValue::Null,
        }
    }
}

/// `_headers(auth)`: the headers of the Android app, in the original's order.
pub fn headers(session: &Session, auth: bool) -> Vec<(String, String)> {
    let user = match &session.user_id {
        PyValue::Null => "guest".to_string(),
        id => id.py_str(),
    };
    let mut out: Vec<(String, String)> = [
        ("Accept", "application/json"),
        ("Accept-Encoding", "gzip"),
        ("X-Client-Auth", X_CLIENT_AUTH),
        ("X-Client-Platform", "0"),
        ("X-Client-Version", APP_VERSION_NAME),
        ("X-Client-Locale", "uk"),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let agent = format!("KD/{APP_VERSION_NAME} Android/14 User/{user}");
    out.push(("User-Agent".into(), agent));
    if !session.uuid.is_empty() {
        out.push(("X-Device-UUID".into(), session.uuid.clone()));
    }
    if auth && !session.token.is_empty() {
        out.push(("Authorization".into(), format!("Bearer {}", session.token)));
    }
    out
}

/// Whether `token` passes the CAPTCHA proof check of `_request` (at most 16384 characters, each
/// a visible ASCII character).
pub fn recaptcha_token_ok(token: &str) -> bool {
    token.chars().count() <= RECAPTCHA_TOKEN_MAX_LENGTH
        && token.chars().all(|c| ('\u{21}'..='\u{7e}').contains(&c))
}

/// One call of `httpx.AsyncClient.request(method, url, headers=..., json=..., params=...)`.
#[derive(Debug)]
pub struct KdRequest {
    pub method: String,
    /// `f"{base_url}{path}"`, before httpx merges and encodes `params`.
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub json: Option<PyValue>,
    pub params: Option<Vec<(String, String)>>,
}

impl KdRequest {
    /// The body httpx sends for `json=` (`py_httpx::encode_json`); `None` without one.
    pub fn body(&self) -> Option<Result<Vec<u8>, PyError>> {
        self.json.as_ref().map(py_httpx::encode_json)
    }
}

/// What the HTTP layer returns: the status, the raw header fields and the (decoded) content.
#[derive(Clone, Debug, Default)]
pub struct KdResponse {
    pub status: i64,
    pub headers: Headers,
    pub content: Vec<u8>,
}

/// The HTTP layer (`httpx.AsyncClient` in the original): sends one request.
pub trait KdHttp: Sync {
    /// A transport failure (`httpx.HTTPError` in the original), passed on unchanged.
    type Error;
    fn request(
        &self,
        request: KdRequest,
    ) -> impl Future<Output = Result<KdResponse, Self::Error>> + Send;
}

/// `on_token`: called with a rotated token; a sync or async callable in the original.
pub type OnToken =
    Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<(), PyError>> + Send>> + Send + Sync>;

/// `KdCaptchaRequired`: the server asks for reCAPTCHA (HTTP 423).
#[derive(Clone, Debug)]
pub struct Captcha {
    /// `recaptcha_link` of the response, any JSON value (`None` when missing).
    pub link: PyValue,
    pub site_key: String,
}

/// `KdError(status, message)`, or `KdCaptchaRequired` when `captcha` is set.
#[derive(Clone, Debug)]
pub struct KdError {
    pub status: i64,
    /// The `message` attribute.
    pub message: String,
    pub captcha: Option<Captcha>,
}

impl KdError {
    fn new(status: i64, message: impl Into<String>) -> Self {
        KdError {
            status,
            message: message.into(),
            captcha: None,
        }
    }

    /// The Python class.
    pub fn class(&self) -> &'static str {
        if self.captcha.is_some() {
            "KdCaptchaRequired"
        } else {
            "KdError"
        }
    }

    /// `str(exc)`: the message, or `HTTP <status>` when it is empty.
    pub fn text(&self) -> String {
        if self.message.is_empty() {
            format!("HTTP {}", self.status)
        } else {
            self.message.clone()
        }
    }
}

/// Why a call failed.
#[derive(Debug)]
pub enum KdFailure<E> {
    /// `KdError` / `KdCaptchaRequired`.
    Kd(Box<KdError>),
    /// `ValueError("Некоректний CAPTCHA-токен")`: nothing was sent.
    InvalidCaptcha,
    /// The HTTP layer failed.
    Http(E),
    /// `on_token` raised.
    OnToken(PyError),
    /// A response body nested past CPython's JSON depth (`RecursionError`, not caught there).
    Json(PyError),
}

impl<E: std::fmt::Display> KdFailure<E> {
    /// `"Class: message"` of the exception the original raises.
    pub fn to_text(&self) -> String {
        match self {
            Self::Kd(e) => format!("{}: {}", e.class(), e.text()),
            Self::InvalidCaptcha => format!("ValueError: {INVALID_CAPTCHA}"),
            Self::Http(e) => e.to_string(),
            Self::OnToken(e) | Self::Json(e) => e.to_string(),
        }
    }
}

fn kd<E>(e: KdError) -> KdFailure<E> {
    KdFailure::Kd(Box::new(e))
}

/// The arguments of `_request` after `method` and `path`.
#[derive(Debug)]
pub struct Call<'a> {
    pub auth: bool,
    pub json_body: Option<PyValue>,
    pub params: Option<Vec<(String, String)>>,
    pub recaptcha_token: &'a str,
}

impl Default for Call<'_> {
    fn default() -> Self {
        Call {
            auth: true,
            json_body: None,
            params: None,
            recaptcha_token: "",
        }
    }
}

/// `text[:n]` in code points.
fn head(text: &str, n: usize) -> &str {
    text.char_indices().nth(n).map_or(text, |(i, _)| &text[..i])
}

/// `KdClient._json(resp)`: the body when it is a JSON object, else `{}`; only a
/// `RecursionError` escapes, as there.
pub fn response_dict(response: &KdResponse) -> Result<IndexMap<String, PyValue>, PyError> {
    match py_httpx::json(&response.content) {
        Ok(value) => Ok(value.into_dict().unwrap_or_default()),
        Err(e) if py_httpx::is_value_error(e.class) => Ok(IndexMap::new()),
        Err(e) => Err(e),
    }
}

fn dict(map: IndexMap<String, PyValue>) -> PyValue {
    PyValue::Dict(map)
}

fn list_field(payload: PyValue, key: &str) -> PyValue {
    match payload
        .into_dict()
        .ok()
        .and_then(|mut d| d.shift_remove(key))
    {
        Some(items @ PyValue::List(_)) => items,
        _ => PyValue::List(Vec::new()),
    }
}

fn params(pairs: &[(&str, &str)]) -> Option<Vec<(String, String)>> {
    Some(
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    )
}

fn body(pairs: Vec<(&str, PyValue)>) -> Option<PyValue> {
    Some(dict(
        pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
    ))
}

/// `KdClient`: one Kyiv Digital session; its owner keeps the token and the UUID.
pub struct KdClient<H> {
    /// `base_url` without trailing slashes.
    pub base_url: String,
    http: H,
    session: Arc<Mutex<Session>>,
    on_token: Option<OnToken>,
}

type Outcome<T, E> = Result<T, KdFailure<E>>;

impl<H: KdHttp> KdClient<H> {
    /// `KdClient(base_url, client=http)`.
    pub fn new(base_url: &str, http: H) -> Self {
        KdClient {
            base_url: base_url.trim_end_matches('/').to_string(),
            http,
            session: Arc::default(),
            on_token: None,
        }
    }

    /// The session the owner reads and sets (`token`, `uuid`, `user_id`); shared, so a call in
    /// flight sees a replacement as the original does.
    pub fn session(&self) -> Arc<Mutex<Session>> {
        Arc::clone(&self.session)
    }

    /// `client.on_token = callback`.
    pub fn set_on_token(&mut self, on_token: Option<OnToken>) {
        self.on_token = on_token;
    }

    fn state(&self) -> std::sync::MutexGuard<'_, Session> {
        self.session.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `_headers(auth)` of the current session.
    pub fn headers(&self, auth: bool) -> Vec<(String, String)> {
        headers(&self.state(), auth)
    }

    /// `_request(method, path, ...)`: the payload dict of a 2xx response.
    pub async fn request(
        &self,
        method: &str,
        path: &str,
        call: Call<'_>,
    ) -> Outcome<PyValue, H::Error> {
        if !recaptcha_token_ok(call.recaptcha_token) {
            return Err(KdFailure::InvalidCaptcha);
        }
        let (mut headers, request_token) = {
            let state = self.state();
            (headers(&state, call.auth), state.token.clone())
        };
        if call.json_body.is_some() {
            headers.push((
                "Content-Type".into(),
                "application/json; charset=utf-8".into(),
            ));
        }
        if !call.recaptcha_token.is_empty() {
            headers.push(("X-ReCaptcha-Token".into(), call.recaptcha_token.into()));
        }
        let request = KdRequest {
            method: method.into(),
            url: format!("{}{path}", self.base_url),
            headers,
            json: call.json_body,
            params: call.params,
        };
        let resp = self.http.request(request).await.map_err(KdFailure::Http)?;
        let rotated = resp.headers.get("X-Auth-Token").filter(|t| !t.is_empty());
        let saved = rotated.and_then(|rotated| {
            let mut state = self.state();
            let rotate = call.auth && state.token == request_token && rotated != state.token;
            rotate.then(|| {
                state.token = rotated.clone();
                rotated
            })
        });
        if let (Some(token), Some(on_token)) = (saved, &self.on_token) {
            on_token(token).await.map_err(KdFailure::OnToken)?;
        }
        let status = resp.status;
        if status == 423 {
            let mut payload = response_dict(&resp).map_err(KdFailure::Json)?;
            let link = payload
                .shift_remove("recaptcha_link")
                .unwrap_or(PyValue::Null);
            let shown = if link.truthy() {
                link.py_str()
            } else {
                String::new()
            };
            log::info!(target: LOG, "Kyiv Digital {method} {path}: 423 CAPTCHA, link={}", head(&shown, 120));
            let message = payload.get("message").filter(|m| m.truthy());
            let message = message.map_or_else(|| "Потрібна reCAPTCHA".into(), PyValue::py_str);
            let captcha = Some(Captcha {
                link,
                site_key: String::new(),
            });
            return Err(kd(KdError {
                status: 423,
                message,
                captcha,
            }));
        }
        if status >= 400 {
            let payload = response_dict(&resp).map_err(KdFailure::Json)?;
            let body = py_httpx::text(&resp.headers, &resp.content);
            let message = match payload.get("message").filter(|m| m.truthy()) {
                Some(m) => m.py_str(),
                None => head(&body, 200).to_string(),
            };
            log::warn!(target: LOG, "Kyiv Digital {method} {path} -> HTTP {status}: {}", head(&body, 400));
            return Err(kd(KdError::new(status, message)));
        }
        if !(200..300).contains(&status) {
            let message = format!("Неочікуваний статус kyiv.digital: HTTP {status}");
            return Err(kd(KdError::new(502, message)));
        }
        if resp.content.is_empty() {
            return response_dict(&resp).map(dict).map_err(KdFailure::Json);
        }
        match py_httpx::json(&resp.content) {
            Ok(payload @ PyValue::Dict(_)) => Ok(payload),
            Ok(_) => Err(kd(KdError::new(
                502,
                "Сервер kyiv.digital повернув некоректний формат відповіді",
            ))),
            Err(e) if py_httpx::is_value_error(e.class) => Err(kd(KdError::new(
                502,
                "Сервер kyiv.digital повернув некоректний JSON",
            ))),
            Err(e) => Err(KdFailure::Json(e)),
        }
    }

    async fn get(&self, path: &str) -> Outcome<PyValue, H::Error> {
        self.request("GET", path, Call::default()).await
    }

    /// `countries()`: `GET /api/v4/login/data`, its `countries` list (else `[]`).
    pub async fn countries(&self) -> Outcome<PyValue, H::Error> {
        let call = Call {
            auth: false,
            ..Call::default()
        };
        let payload = self.request("GET", "/api/v4/login/data", call).await?;
        Ok(list_field(payload, "countries"))
    }

    /// `request_code(phone, recaptcha_token=...)`: `POST /api/v4/login` (the server sends an SMS).
    pub async fn request_code(
        &self,
        phone: &str,
        recaptcha_token: &str,
    ) -> Outcome<PyValue, H::Error> {
        let json_body = body(vec![("phone", text(phone))]);
        let call = Call {
            auth: false,
            json_body,
            params: None,
            recaptcha_token,
        };
        self.request("POST", "/api/v4/login", call).await
    }

    /// `verify(phone, code, fcm_token, recaptcha_token=...)`: `POST /api/v4/login/verify`.
    pub async fn verify(
        &self,
        phone: &str,
        code: &str,
        fcm_token: Option<&str>,
        recaptcha_token: &str,
    ) -> Outcome<PyValue, H::Error> {
        let device = dict(device_map(fcm_token, &self.state().uuid.clone()));
        let fields = vec![
            ("phone", text(phone)),
            ("code", text(code)),
            ("method", PyValue::Int(py_value::PyInt::Small(AUTH_SMS))),
            ("device", device),
        ];
        let call = Call {
            auth: false,
            json_body: body(fields),
            params: None,
            recaptcha_token,
        };
        self.request("POST", "/api/v4/login/verify", call).await
    }

    /// `refresh(fcm_token)`: `POST /api/v3/auth/refresh`.
    pub async fn refresh(&self, fcm_token: Option<&str>) -> Outcome<PyValue, H::Error> {
        let device = dict(device_map(fcm_token, &self.state().uuid.clone()));
        let call = Call {
            json_body: body(vec![("device", device)]),
            ..Call::default()
        };
        self.request("POST", "/api/v3/auth/refresh", call).await
    }

    /// `logout()`: `POST /api/v3/auth/logout`.
    pub async fn logout(&self) -> Outcome<(), H::Error> {
        self.request("POST", "/api/v3/auth/logout", Call::default())
            .await
            .map(drop)
    }

    /// `dtek_list()`: `GET /api/v3/dtek` (objects and schedule_state).
    pub async fn dtek_list(&self) -> Outcome<PyValue, H::Error> {
        self.get("/api/v3/dtek").await
    }

    /// `dtek_schedule(address_id)`: `GET /api/v4/dtek/{address_id}`.
    pub async fn dtek_schedule(
        &self,
        address_id: impl std::fmt::Display,
    ) -> Outcome<PyValue, H::Error> {
        self.get(&format!("/api/v4/dtek/{address_id}")).await
    }

    /// `add_dtek_address(ao=..., premise=...)`: `POST /api/v4/dtek` with the non-empty fields.
    pub async fn add_dtek_address(
        &self,
        ao: Option<&str>,
        premise: Option<&str>,
    ) -> Outcome<PyValue, H::Error> {
        let fields = [("ao", ao), ("premise", premise)]
            .into_iter()
            .filter_map(|(k, v)| v.filter(|v| !v.is_empty()).map(|v| (k, text(v))))
            .collect();
        let call = Call {
            json_body: body(fields),
            ..Call::default()
        };
        self.request("POST", "/api/v4/dtek", call).await
    }

    /// `delete_dtek_address(address_id)`: `DELETE /api/v3/dtek/{address_id}`.
    pub async fn delete_dtek_address(
        &self,
        address_id: impl std::fmt::Display,
    ) -> Outcome<PyValue, H::Error> {
        self.request(
            "DELETE",
            &format!("/api/v3/dtek/{address_id}"),
            Call::default(),
        )
        .await
    }

    /// `set_dtek_notifications(address_id, enabled=..., at_night=...)`.
    pub async fn set_dtek_notifications(
        &self,
        address_id: impl std::fmt::Display,
        enabled: bool,
        at_night: bool,
    ) -> Outcome<PyValue, H::Error> {
        let fields = vec![
            ("enabled", PyValue::Bool(enabled)),
            ("at_night", PyValue::Bool(at_night)),
        ];
        let call = Call {
            json_body: body(fields),
            ..Call::default()
        };
        let path = format!("/api/v4/dtek/{address_id}/notification-settings");
        self.request("PUT", &path, call).await
    }

    /// `guess_dtek_streets(search)`: the `streets` list (else `[]`).
    pub async fn guess_dtek_streets(&self, search: &str) -> Outcome<PyValue, H::Error> {
        let call = Call {
            params: params(&[("search", search)]),
            ..Call::default()
        };
        let payload = self
            .request("GET", "/api/v3/guess/dtek/street", call)
            .await?;
        Ok(list_field(payload, "streets"))
    }

    /// `guess_dtek_aos(street, search)`: the `aos` list (else `[]`).
    pub async fn guess_dtek_aos(&self, street: &str, search: &str) -> Outcome<PyValue, H::Error> {
        let call = Call {
            params: params(&[("street", street), ("search", search)]),
            ..Call::default()
        };
        let payload = self.request("GET", "/api/v3/guess/dtek/ao", call).await?;
        Ok(list_field(payload, "aos"))
    }

    /// `ukrenergo_state()`: `GET /api/v3/ukrenergo/state`.
    pub async fn ukrenergo_state(&self) -> Outcome<PyValue, H::Error> {
        self.get("/api/v3/ukrenergo/state").await
    }

    /// `user_subscriptions()`: `GET /api/v3/user/subscriptions`.
    pub async fn user_subscriptions(&self) -> Outcome<PyValue, H::Error> {
        self.get("/api/v3/user/subscriptions").await
    }

    /// `change_notification(topic_id, state)`: `POST /api/v3/user/subscriptions/{topic_id}`.
    pub async fn change_notification(
        &self,
        topic_id: impl std::fmt::Display,
        state: bool,
    ) -> Outcome<PyValue, H::Error> {
        let fields = vec![
            ("state", PyValue::Bool(state)),
            ("recommended", PyValue::Null),
        ];
        let call = Call {
            json_body: body(fields),
            ..Call::default()
        };
        self.request(
            "POST",
            &format!("/api/v3/user/subscriptions/{topic_id}"),
            call,
        )
        .await
    }
}
