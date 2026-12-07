//! The YASNO HTTP API client and its MSAL B2C sign-in (authorization code + PKCE)
//! (`app/yasno_client.py`, GLOSSARY: YASNO) over the [`YasnoHttp`] trait, with the token store
//! behind [`MetaStore`] and randomness behind [`Secrets`]. [`HttpxClient`] is the HTTP layer the
//! original builds itself (`YasnoClient::from_settings`).

mod text;
mod wire;

pub use text::response_text;
pub use wire::{
    Body, Clock as CookieClock, HttpxClient, YasnoCall, YasnoHttp, YasnoResponse, build_request,
    default_headers, flatten, primitive,
};

use base64::Engine;
use config_rs::port::api::Settings;
use indexmap::IndexMap;
use py_value::{PyError, PyInt, PyValue};
use sha2::Digest;
use std::sync::{Arc, Mutex, PoisonError};

pub const NOTIFICATION_SERVICE: &str = "notification-service";
pub const BLACKOUT_SERVICE: &str = "blackout-service";
pub const ADDRESS_SERVICE: &str = "address-service-main";
pub const ACCOUNT_SERVICE: &str = "account-service";
const VERIFIER_CHARS: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789.-_";
pub const PKCE_VERIFIER_LEN: usize = 43;
pub const PLATFORM: &str = "Android";
pub const PUSH_PLATFORM: &str = "android";
/// The suffix of the app's DeviceId after the android_id.
pub const ANDROID_ID_SUFFIX: &str = "hecysGsplf1";
pub const APP_VERSION: &str = "1.2.23";
pub const APP_VERSION_CODE: &str = "465441";
const LOG: &str = "dtek.yasno_client";
/// `urllib.parse.uses_params`: the schemes whose last path segment loses its `;params`.
const USES_PARAMS: [&str; 16] = [
    "", "ftp", "hdl", "prospero", "http", "imap", "https", "shttp", "rtsp", "rtsps", "rtspu",
    "sip", "sips", "mms", "sftp", "tel",
];

/// Randomness (`secrets` in the original).
pub trait Secrets: Send + Sync {
    /// `secrets.token_bytes(n)`.
    fn token_bytes(&self, n: usize) -> Result<Vec<u8>, PyError>;

    /// `secrets.randbelow(n)` for `n > 0` (`SystemRandom._randbelow`).
    fn below(&self, n: usize) -> Result<usize, PyError> {
        let bits = usize::BITS - n.leading_zeros();
        let size = bits.div_ceil(8) as usize;
        loop {
            let bytes = self.token_bytes(size)?;
            let r = bytes
                .iter()
                .fold(0usize, |acc, b| (acc << 8) | usize::from(*b));
            let r = r >> (size as u32 * 8 - bits);
            if r < n {
                return Ok(r);
            }
        }
    }
}

/// The OS CSPRNG (`os.urandom`).
pub struct OsSecrets;

impl Secrets for OsSecrets {
    fn token_bytes(&self, n: usize) -> Result<Vec<u8>, PyError> {
        let mut bytes = vec![0; n];
        getrandom::fill(&mut bytes).map_err(|e| PyError::new("OSError", e.to_string()))?;
        Ok(bytes)
    }
}

/// `secrets.token_urlsafe(n)`.
pub fn token_urlsafe(secrets: &dyn Secrets, n: usize) -> Result<String, PyError> {
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(secrets.token_bytes(n)?))
}

/// `secrets.token_hex(n)`.
pub fn token_hex(secrets: &dyn Secrets, n: usize) -> Result<String, PyError> {
    let bytes = secrets.token_bytes(n)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// `_code_verifier()`: 43 characters of `[A-Za-z0-9.-_]`.
pub fn code_verifier(secrets: &dyn Secrets) -> Result<String, PyError> {
    let chars: Vec<char> = VERIFIER_CHARS.chars().collect();
    (0..PKCE_VERIFIER_LEN)
        .map(|_| Ok(chars[secrets.below(chars.len())?]))
        .collect()
}

/// `_code_challenge(verifier)`: base64url of SHA-256 without padding.
pub fn code_challenge(verifier: &str) -> String {
    let digest = sha2::Sha256::digest(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

/// `_token_endpoint(authority)`: the B2C token endpoint with the tenant and policy of
/// `authority` (`urlparse`, so a `;params` tail of the last path segment is dropped).
pub fn token_endpoint<E>(authority: &str) -> Result<String, Failure<E>> {
    let parts = py_net::urlsplit::urlsplit(authority)
        .map_err(|e| Failure::Py(PyError::new("ValueError", e.message)))?;
    let mut path = parts.path.as_str();
    if USES_PARAMS.contains(&parts.scheme.as_str()) {
        let from = path.rfind('/').unwrap_or(0);
        if let Some(i) = path[from..].find(';') {
            path = &path[..from + i];
        }
    }
    if parts.netloc.is_empty() {
        return Err(auth_error("YASNO_AUTHORITY не містить домену"));
    }
    Ok(format!(
        "{}://{}{}/oauth2/v2.0/token",
        parts.scheme,
        parts.netloc,
        path.trim_end_matches('/')
    ))
}

/// `_auth_scope(scope)`: the words of `scope`, then `openid` and `offline_access`, each once.
pub fn auth_scope(scope: &str) -> String {
    let mut words: Vec<&str> = Vec::new();
    let extra = ["openid", "offline_access"];
    for word in scope.split(py_text::is_space).chain(extra) {
        if !word.is_empty() && !words.contains(&word) {
            words.push(word);
        }
    }
    words.join(" ")
}

/// `YasnoError(status, message)`, or `YasnoAuthError(message, status)` when `auth` is set.
#[derive(Clone, Debug, PartialEq)]
pub struct YasnoError {
    pub auth: bool,
    pub status: i64,
    /// The `message` attribute.
    pub message: String,
}

impl YasnoError {
    /// The Python class.
    pub fn class(&self) -> &'static str {
        if self.auth {
            "YasnoAuthError"
        } else {
            "YasnoError"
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
pub enum Failure<E> {
    /// `YasnoError` / `YasnoAuthError`.
    Yasno(YasnoError),
    /// `YasnoNotAuthorized(message)`.
    NotAuthorized(String),
    /// Another exception: `ValueError`, the store's, an `AttributeError` of a missing store,
    /// `RecursionError` of a response nested past CPython's JSON depth.
    Py(PyError),
    /// The HTTP layer failed.
    Http(E),
}

impl<E: std::fmt::Display> Failure<E> {
    /// `"Class: message"` of the exception the original raises.
    pub fn to_text(&self) -> String {
        match self {
            Self::Yasno(e) => format!("{}: {}", e.class(), e.text()),
            Self::NotAuthorized(m) => format!("YasnoNotAuthorized: {m}"),
            Self::Py(e) => e.to_string(),
            Self::Http(e) => e.to_string(),
        }
    }
}

impl<E> From<PyError> for Failure<E> {
    fn from(e: PyError) -> Self {
        Failure::Py(e)
    }
}

fn auth_error<E>(message: &str) -> Failure<E> {
    Failure::Yasno(YasnoError {
        auth: true,
        status: 401,
        message: message.to_string(),
    })
}

fn yasno_error<E>(status: i64, message: impl Into<String>) -> Failure<E> {
    Failure::Yasno(YasnoError {
        auth: false,
        status,
        message: message.into(),
    })
}

type Outcome<T, E> = Result<T, Failure<E>>;

/// The token store (YasnoStore's `meta_*` in the original): JSON values by key.
pub trait MetaStore: Send + Sync {
    /// `meta_get(key)`: `None` ([`PyValue::Null`]) when missing.
    fn meta_get(&self, key: &str) -> Result<PyValue, PyError>;
    fn meta_set(&self, key: &str, value: &PyValue) -> Result<(), PyError>;
    fn meta_del(&self, keys: &[&str]) -> Result<(), PyError>;
}

/// The store argument of a method: `None` raises the original's `AttributeError` where it is used.
fn needed<'a>(
    store: Option<&'a dyn MetaStore>,
    method: &str,
) -> Result<&'a dyn MetaStore, PyError> {
    store.ok_or_else(|| {
        PyError::new(
            "AttributeError",
            format!("'NoneType' object has no attribute '{method}'"),
        )
    })
}

fn text(s: &str) -> PyValue {
    PyValue::Str(s.to_string())
}

fn int(i: i64) -> PyValue {
    PyValue::Int(PyInt::Small(i))
}

fn get(value: &PyValue, key: &str) -> PyValue {
    value.get(key).cloned().unwrap_or(PyValue::Null)
}

fn fields(pairs: Vec<(&str, PyValue)>) -> IndexMap<String, PyValue> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

/// `text[:n]` in code points.
fn head(text: &str, n: usize) -> &str {
    text.char_indices().nth(n).map_or(text, |(i, _)| &text[..i])
}

/// `a or b`.
fn or(a: PyValue, b: PyValue) -> PyValue {
    if a.truthy() { a } else { b }
}

/// `YasnoClient._json(resp)`: the body when it is a JSON object, else `{}`; only a
/// `RecursionError` escapes.
pub fn response_dict(response: &YasnoResponse) -> Result<IndexMap<String, PyValue>, PyError> {
    match py_httpx::json(&response.content) {
        Ok(value) => Ok(value.into_dict().unwrap_or_default()),
        Err(e) if py_httpx::is_value_error(e.class) => Ok(IndexMap::new()),
        Err(e) => Err(e),
    }
}

/// The SSL context of the original: `ssl.create_default_context()` (the system's trust store)
/// plus the anchors of `ca_bundle` when it is not empty (all or nothing, as OpenSSL loads them;
/// the original's warning otherwise), with httpcore's `http/1.1` ALPN.
pub fn build_tls_context(ca_bundle: &str) -> std::io::Result<Arc<proxy_rs_rustls::ClientConfig>> {
    if ca_bundle.is_empty() {
        static DEFAULT_HTTP11: std::sync::OnceLock<Arc<proxy_rs_rustls::ClientConfig>> =
            std::sync::OnceLock::new();
        if let Some(config) = DEFAULT_HTTP11.get() {
            return Ok(config.clone());
        }
        let mut config = (*google_fcm::default_tls_config()?).clone();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let arc = Arc::new(config);
        let _ = DEFAULT_HTTP11.set(arc.clone());
        return Ok(arc);
    }
    let mut roots = proxy_rs_rustls::RootCertStore::empty();
    roots.add_parsable_certificates(google_fcm::native_root_certs().iter().cloned());
    match kd_client_rs::port::api::ca_anchors(ca_bundle) {
        Ok(anchors) => {
            roots.add_parsable_certificates(anchors);
        }
        Err(_) => log::warn!(
            target: LOG,
            "YASNO_CA_BUNDLE: файл {ca_bundle} не знайдено, працюємо без нього"
        ),
    }
    let mut config = (*google_fcm::tls_config(roots)?).clone();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

use tokio_rustls::rustls as proxy_rs_rustls;

/// What the original keeps on the client: `_token`, `_auth_state` (`None` is
/// [`PyValue::Null`]) and `_android_id`.
#[derive(Clone, Debug)]
pub struct ClientState {
    pub token: IndexMap<String, PyValue>,
    pub auth_state: PyValue,
    pub android_id: Option<String>,
}

/// `YasnoClient`: the HTTP session of YASNO; the caller (YasnoService) keeps the token and the
/// PKCE state in its store.
pub struct YasnoClient<H> {
    pub settings: Settings,
    store: Mutex<Option<Arc<dyn MetaStore>>>,
    http: H,
    secrets: Arc<dyn Secrets>,
    state: Mutex<ClientState>,
    refresh_lock: tokio::sync::Mutex<()>,
}

impl YasnoClient<HttpxClient> {
    /// `YasnoClient(settings, store, ca_bundle=...)`: the client builds its own HTTP layer,
    /// `httpx.AsyncClient(timeout=settings.request_timeout, verify=<the SSL context>,
    /// **provider_http_options(settings))`. `Err` is `provider_http_options`'s `ValueError`.
    pub fn from_settings(
        settings: Settings,
        store: Option<Arc<dyn MetaStore>>,
        ca_bundle: &str,
    ) -> Result<Self, proxy_rs::port::api::ProxyError> {
        let bundle = if ca_bundle.is_empty() {
            settings.yasno_ca_bundle.clone()
        } else {
            ca_bundle.to_string()
        };
        let verify = match build_tls_context(&bundle) {
            Ok(config) => proxy_rs::port::api::Verify::Config(config),
            Err(_) => proxy_rs::port::api::Verify::Default,
        };
        let options =
            http_client_rs::port::api::provider_http_options(Some(&settings), None, true)?;
        let transport = options.transport(verify)?;
        let http = HttpxClient::new(transport, settings.request_timeout);
        Ok(YasnoClient::new(settings, store, http, Arc::new(OsSecrets)))
    }

    /// The HTTP layer's cookie clock from `clock` (rust/app's core mode: its clock, ADR-020).
    pub fn with_clock(mut self, clock: CookieClock) -> Self {
        self.http = self.http.with_clock(clock);
        self
    }
}

impl<H: YasnoHttp> YasnoClient<H> {
    /// `YasnoClient(settings, store, http=http)` with `secrets` as its randomness.
    pub fn new(
        settings: Settings,
        store: Option<Arc<dyn MetaStore>>,
        http: H,
        secrets: Arc<dyn Secrets>,
    ) -> Self {
        YasnoClient {
            settings,
            store: Mutex::new(store),
            http,
            secrets,
            state: Mutex::new(ClientState {
                token: IndexMap::new(),
                auth_state: PyValue::Null,
                android_id: None,
            }),
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// The HTTP layer (`client._client`).
    pub fn http(&self) -> &H {
        &self.http
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ClientState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn attached(&self) -> Option<Arc<dyn MetaStore>> {
        self.store
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// `client._store = store`.
    pub fn set_store(&self, store: Option<Arc<dyn MetaStore>>) {
        *self.store.lock().unwrap_or_else(PoisonError::into_inner) = store;
    }

    /// `_token`, `_auth_state` and `_android_id`.
    pub fn state(&self) -> ClientState {
        self.lock().clone()
    }

    /// `client._token = token`.
    pub fn set_token(&self, token: IndexMap<String, PyValue>) {
        self.lock().token = token;
    }

    /// `client._auth_state = value`.
    pub fn set_auth_state(&self, value: PyValue) {
        self.lock().auth_state = value;
    }

    /// `aclose()`.
    pub async fn aclose(&self) {
        self.http.aclose().await;
    }

    /// `auth_state()`: the PKCE state, `{}` when there is none.
    pub fn auth_state(&self) -> PyValue {
        or(
            self.lock().auth_state.clone(),
            PyValue::Dict(IndexMap::new()),
        )
    }

    /// `access_token()`: the access token (any value the token response gave), `""` without one.
    pub fn access_token(&self) -> PyValue {
        or(get_in(&self.lock().token, "access_token"), text(""))
    }

    fn get_android_id(&self, store: Option<&dyn MetaStore>) -> Result<String, PyError> {
        if let Some(id) = self.lock().android_id.clone().filter(|i| !i.is_empty()) {
            return Ok(id);
        }
        if let Some(store) = store
            && let Ok(id) = store.meta_get("android_id")?.into_str()
            && !id.is_empty()
        {
            self.lock().android_id = Some(id.clone());
            return Ok(id);
        }
        let configured = &self.settings.yasno_android_id;
        if !configured.is_empty() {
            self.lock().android_id = Some(configured.clone());
            return Ok(configured.clone());
        }
        let id = token_hex(&*self.secrets, 8)?;
        self.lock().android_id = Some(id.clone());
        if let Some(store) = store {
            store.meta_set("android_id", &text(&id))?;
        }
        Ok(id)
    }

    /// `android_device_id(store)`: the DeviceId of the User-Agent and of push data (android_id
    /// and the app's suffix), kept in the store.
    pub fn android_device_id(&self, store: Option<&dyn MetaStore>) -> Result<String, PyError> {
        if let Some(store) = store
            && let Ok(full) = store.meta_get("device_id")?.into_str()
            && !full.is_empty()
        {
            return Ok(full);
        }
        let full = self.get_android_id(store)? + ANDROID_ID_SUFFIX;
        if let Some(store) = store {
            store.meta_set("device_id", &text(&full))?;
        }
        Ok(full)
    }

    /// `_user_agent()`: the app's User-Agent.
    pub fn user_agent(&self) -> Result<String, PyError> {
        let s = &self.settings;
        let device = self.android_device_id(self.attached().as_deref())?;
        Ok(format!(
            "YasnoApp-{APP_VERSION} ({APP_VERSION_CODE}) (Android {}; SDK {}; Device {}; DeviceId {device})",
            s.yasno_android_release, s.yasno_android_sdk, s.yasno_android_device
        ))
    }

    /// `_headers()`: the app's headers, in the original's order.
    pub fn headers(&self) -> Result<Vec<(String, String)>, PyError> {
        let mut out: Vec<(String, String)> = [
            ("Accept-Encoding", "gzip".to_string()),
            ("Connection", "Keep-Alive".to_string()),
            ("User-Agent", self.user_agent()?),
            ("X-Platform", PLATFORM.to_string()),
            ("Content-Type", "application/json".to_string()),
            ("x-goog-api-key", self.settings.yasno_goog_api_key.clone()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let mut token = get_in(&self.lock().token, "access_token");
        if !token.truthy()
            && let Some(store) = self.attached()
        {
            token = match store.meta_get("token")? {
                tokens @ PyValue::Dict(_) => get(&tokens, "access_token"),
                _ => text(""),
            };
        }
        if token.truthy() {
            out.push(("Authorization".into(), format!("Bearer {}", token.py_str())));
        }
        Ok(out)
    }

    /// `base_url`: the API base with one trailing slash.
    pub fn base_url(&self) -> String {
        format!(
            "{}/",
            self.settings.yasno_api_base_url.trim_end_matches('/')
        )
    }

    /// `service_base`: the base URL of each service.
    pub fn service_base(&self) -> IndexMap<String, String> {
        let base = self.base_url();
        [
            NOTIFICATION_SERVICE,
            BLACKOUT_SERVICE,
            ADDRESS_SERVICE,
            ACCOUNT_SERVICE,
        ]
        .iter()
        .map(|s| (s.to_string(), format!("{base}{s}/")))
        .collect()
    }

    async fn post_form(
        &self,
        url: PyValue,
        data: Vec<(&str, PyValue)>,
    ) -> Outcome<YasnoResponse, H::Error> {
        let url = url
            .into_str()
            .map_err(|url| Failure::Py(url_type_error(&url)))?;
        let call = YasnoCall {
            method: "POST".into(),
            url,
            headers: None,
            body: Body::Form(data.into_iter().map(|(k, v)| (k.to_string(), v)).collect()),
            params: None,
        };
        self.http.request(call).await.map_err(Failure::Http)
    }

    /// `init_auth(store, redirect_uri=...)`: a new PKCE state, saved to `store`; `{auth_url,
    /// state}` for the browser.
    pub async fn init_auth(
        &self,
        store: Option<&dyn MetaStore>,
        redirect_uri: Option<&str>,
    ) -> Outcome<PyValue, H::Error> {
        let _guard = self.refresh_lock.lock().await;
        let s = &self.settings;
        let redirect = [
            redirect_uri.unwrap_or(""),
            s.yasno_auth_redirect_uri.as_str(),
        ]
        .into_iter()
        .find(|r| !r.is_empty())
        .unwrap_or(&s.yasno_app_redirect_uri)
        .to_string();
        let state = token_urlsafe(&*self.secrets, 20)?;
        let verifier = code_verifier(&*self.secrets)?;
        let endpoint = token_endpoint(&s.yasno_authority)?;
        let auth = PyValue::Dict(fields(vec![
            ("state", text(&state)),
            ("code_verifier", text(&verifier)),
            ("token_endpoint", text(&endpoint)),
            ("redirect_uri", text(&redirect)),
        ]));
        self.lock().auth_state = auth.clone();
        needed(store, "meta_set")?.meta_set("auth_state", &auth)?;
        let params = [
            ("client_id", s.yasno_client_id.as_str()),
            ("redirect_uri", &redirect),
            ("response_type", "code"),
            ("scope", &auth_scope(&s.yasno_scope)),
            ("code_challenge", &code_challenge(&verifier)),
            ("code_challenge_method", "S256"),
            ("state", &state),
        ];
        let auth_url = format!(
            "{}/oauth2/v2.0/authorize?{}",
            s.yasno_authority.trim_end_matches('/'),
            py_httpx::urlencode(&params)
        );
        Ok(PyValue::Dict(fields(vec![
            ("auth_url", text(&auth_url)),
            ("state", text(&state)),
        ])))
    }

    /// `complete_auth(store, code, state, redirect_uri=None)`: the code exchanged for tokens
    /// (`POST <token endpoint>`), kept and saved; the token response.
    pub async fn complete_auth(
        &self,
        store: Option<&dyn MetaStore>,
        code: &str,
        state: &PyValue,
        redirect_uri: Option<&str>,
    ) -> Outcome<PyValue, H::Error> {
        let _guard = self.refresh_lock.lock().await;
        if !self.auth_state().truthy()
            && let Some(store) = store
        {
            let loaded = or(
                store.meta_get("auth_state")?,
                PyValue::Dict(IndexMap::new()),
            );
            self.lock().auth_state = loaded;
        }
        let auth = self.auth_state();
        let complete = matches!(auth, PyValue::Dict(_))
            && get(&auth, "state").truthy()
            && get(&auth, "code_verifier").truthy();
        if !complete {
            return Err(auth_error(
                "Стан авторизації втрачений (перевірте state/redirect).",
            ));
        }
        let given = if state.truthy() {
            state.py_str()
        } else {
            String::new()
        };
        if get(&auth, "state") != text(py_text::strip(&given)) {
            return Err(auth_error("Стан (state) не збігається; повторіть вхід."));
        }
        let mut endpoint = get(&auth, "token_endpoint");
        if !endpoint.truthy() {
            endpoint = text(&token_endpoint(&self.settings.yasno_authority)?);
        }
        let original = get(&auth, "redirect_uri");
        let redirect = redirect_uri.unwrap_or("");
        if original.truthy() && !redirect.is_empty() && text(redirect) != original {
            return Err(auth_error(
                "Redirect URI не збігається з початком авторизації.",
            ));
        }
        let s = &self.settings;
        let redirect = [redirect, s.yasno_auth_redirect_uri.as_str()]
            .into_iter()
            .find(|r| !r.is_empty())
            .unwrap_or(&s.yasno_app_redirect_uri);
        let data = vec![
            ("grant_type", text("authorization_code")),
            ("client_id", text(&s.yasno_client_id)),
            ("redirect_uri", or(original, text(redirect))),
            ("scope", text(&auth_scope(&s.yasno_scope))),
            ("code", text(code)),
            ("code_verifier", get(&auth, "code_verifier")),
        ];
        let resp = self.post_form(endpoint, data).await?;
        let payload = token_payload(&resp, "B2C token", "B2C: відповідь без access_token")?;
        let token = stored_token(&payload);
        {
            let mut state = self.lock();
            state.token = token.clone();
            state.auth_state = PyValue::Null;
        }
        let store = needed(store, "meta_del")?;
        store.meta_del(&["auth_state"])?;
        store.meta_set("token", &PyValue::Dict(token))?;
        Ok(PyValue::Dict(payload))
    }

    /// `refresh(store)`: the access token renewed with the refresh token.
    pub async fn refresh(&self, store: Option<&dyn MetaStore>) -> Outcome<PyValue, H::Error> {
        let _guard = self.refresh_lock.lock().await;
        self.refresh_token(store).await
    }

    async fn refresh_token(&self, store: Option<&dyn MetaStore>) -> Outcome<PyValue, H::Error> {
        let refresh = get_in(&self.lock().token, "refresh_token");
        if !refresh.truthy() {
            return Err(Failure::NotAuthorized(
                "Токен не збережено; ввійдіть заново.".into(),
            ));
        }
        let s = &self.settings;
        let endpoint = token_endpoint(&s.yasno_authority)?;
        let data = vec![
            ("grant_type", text("refresh_token")),
            ("client_id", text(&s.yasno_client_id)),
            ("scope", text(&auth_scope(&s.yasno_scope))),
            ("audience", text(&s.yasno_client_id)),
            ("refresh_token", refresh.clone()),
        ];
        let resp = self.post_form(text(&endpoint), data).await?;
        let missing = "B2C refresh: відповідь без access_token";
        let mut payload = token_payload(&resp, "B2C refresh", missing)?;
        if !get_in(&payload, "refresh_token").truthy() {
            payload.insert("refresh_token".into(), refresh);
        }
        let id_token = get_in(&self.lock().token, "id_token");
        if !get_in(&payload, "id_token").truthy() && id_token.truthy() {
            payload.insert("id_token".into(), id_token);
        }
        let token = stored_token(&payload);
        self.lock().token = token.clone();
        needed(store, "meta_set")?.meta_set("token", &PyValue::Dict(token))?;
        Ok(PyValue::Dict(payload))
    }

    /// `logout(store)`: the local session forgotten (the B2C cookie logout is the browser's).
    pub async fn logout(&self, store: Option<&dyn MetaStore>) -> Outcome<(), H::Error> {
        let _guard = self.refresh_lock.lock().await;
        {
            let mut state = self.lock();
            state.token = IndexMap::new();
            state.auth_state = PyValue::Null;
        }
        needed(store, "meta_del")?.meta_del(&["token", "auth_state"])?;
        Ok(())
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        headers: Vec<(String, String)>,
        json_body: &Option<PyValue>,
        params: &Option<Vec<(String, PyValue)>>,
    ) -> Outcome<YasnoResponse, H::Error> {
        let call = YasnoCall {
            method: method.into(),
            url: format!("{}{path}", self.base_url()),
            headers: Some(headers),
            body: json_body.clone().map_or(Body::Empty, Body::Json),
            params: params.clone(),
        };
        self.http.request(call).await.map_err(Failure::Http)
    }

    /// `_request(method, path, json_body, params)`: one API call; a 401 is retried once after a
    /// token refresh (unless another call refreshed meanwhile). The payload: a dict or a list.
    pub async fn request(
        &self,
        method: &str,
        path: &str,
        json_body: Option<PyValue>,
        params: Option<Vec<(String, PyValue)>>,
    ) -> Outcome<PyValue, H::Error> {
        let headers = self.headers()?;
        let auth = authorization(&headers).map(str::to_string);
        let mut resp = self
            .send(method, path, headers, &json_body, &params)
            .await?;
        let refreshable = || get_in(&self.lock().token, "refresh_token").truthy();
        if resp.status == 401 && self.attached().is_some() && refreshable() {
            {
                let _guard = self.refresh_lock.lock().await;
                if authorization(&self.headers()?) == auth.as_deref() {
                    self.refresh_token(self.attached().as_deref()).await?;
                }
            }
            let headers = self.headers()?;
            resp = self
                .send(method, path, headers, &json_body, &params)
                .await?;
        }
        let status = resp.status;
        if status == 401 {
            return Err(Failure::NotAuthorized(
                "Токен YASN\u{43e} застарілий або незаданий".into(),
            ));
        }
        if status >= 400 {
            let payload = PyValue::Dict(response_dict(&resp)?);
            let found = or(get(&payload, "message"), get(&payload, "ErrorDetails"));
            let mut message = if found.truthy() {
                found.py_str()
            } else {
                String::new()
            };
            if message.is_empty() {
                let mut msg = response_text(&resp.headers, &resp.content)?;
                match py_value::loads(&msg) {
                    Ok(value) => msg = value.py_str(),
                    Err(py_value::DecodeError::Json(_)) => {}
                    Err(py_value::DecodeError::Other(e)) if e.class == "ValueError" => {}
                    Err(py_value::DecodeError::Other(e)) => return Err(Failure::Py(e)),
                }
                message = head(&msg, 300).to_string();
            }
            log::warn!(target: LOG, "YASN\u{43e} {method} {path} -> HTTP {status}");
            if message.is_empty() {
                message = format!("HTTP {status}");
            }
            return Err(yasno_error(status, message));
        }
        if !(200..300).contains(&status) {
            let message = format!("Неочікуваний статус YASN\u{43e} API: HTTP {status}");
            return Err(yasno_error(502, message));
        }
        if resp.content.is_empty() {
            return Ok(PyValue::Dict(response_dict(&resp)?));
        }
        match py_httpx::json(&resp.content) {
            Ok(payload @ (PyValue::Dict(_) | PyValue::List(_))) => Ok(payload),
            Ok(_) => Ok(PyValue::Dict(IndexMap::new())),
            Err(e) if py_httpx::is_value_error(e.class) => {
                Err(yasno_error(502, "Сервер повернув некоректний JSON"))
            }
            Err(e) => Err(Failure::Py(e)),
        }
    }

    async fn call(&self, method: &str, path: &str) -> Outcome<PyValue, H::Error> {
        self.request(method, path, None, None).await
    }

    async fn post_json(
        &self,
        path: &str,
        body: Vec<(&str, PyValue)>,
    ) -> Outcome<PyValue, H::Error> {
        self.request("POST", path, Some(PyValue::Dict(fields(body))), None)
            .await
    }

    async fn get_with(
        &self,
        path: &str,
        params: Vec<(&str, PyValue)>,
    ) -> Outcome<PyValue, H::Error> {
        let params = params
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        self.request("GET", path, None, Some(params)).await
    }

    fn push_body(fcm_token: &str, hash: &str, device_id: &str) -> Vec<(&'static str, PyValue)> {
        vec![
            ("deviceId", text(device_id)),
            ("token", text(fcm_token)),
            ("hashData", text(hash)),
            ("platform", text(PUSH_PLATFORM)),
        ]
    }

    /// `register_push_data(fcm_token=..., device_id=...)`: binds the FCM token to the account.
    pub async fn register_push_data(
        &self,
        fcm_token: &str,
        device_id: &str,
    ) -> Outcome<PyValue, H::Error> {
        let body = Self::push_body(fcm_token, "", device_id);
        self.post_json("notification-service/user-push-data", body)
            .await
    }

    /// `attempt_push_data(fcm_token=..., device_id=...)`: the registration (sends a code).
    pub async fn attempt_push_data(
        &self,
        fcm_token: &str,
        device_id: &str,
    ) -> Outcome<PyValue, H::Error> {
        let body = Self::push_body(fcm_token, "", device_id);
        self.post_json("notification-service/user-push-data/attempt", body)
            .await
    }

    /// `verify_push_data(fcm_token=..., code=..., device_id=...)`: confirms the code.
    pub async fn verify_push_data(
        &self,
        fcm_token: &str,
        code: Option<&str>,
        device_id: &str,
    ) -> Outcome<PyValue, H::Error> {
        let code = py_text::strip(code.unwrap_or(""));
        let body = Self::push_body(fcm_token, code, device_id);
        self.post_json("notification-service/user-push-data/verify", body)
            .await
    }

    /// `logout_push_data(device_id=...)`.
    pub async fn logout_push_data(&self, device_id: &str) -> Outcome<PyValue, H::Error> {
        let body = vec![("deviceId", text(device_id))];
        self.post_json("notification-service/user-push-data/logout", body)
            .await
    }

    /// `set_notification_settings(enabled=..., at_night=...)`: the current settings read, then
    /// written back with the blackout switch and the night flag.
    pub async fn set_notification_settings(
        &self,
        enabled: bool,
        at_night: bool,
    ) -> Outcome<PyValue, H::Error> {
        let current = self.get_notification_settings().await?;
        let on = match &get(&current, "isEnabled") {
            PyValue::Bool(on) => Some(*on),
            _ => None,
        };
        let (Ok(mut body), Some(on)) = (current.into_dict(), on) else {
            return Err(yasno_error(
                502,
                "Сервер повернув некоректні налаштування сповіщень",
            ));
        };
        body.insert("isEnabled".into(), PyValue::Bool(on || enabled));
        body.insert(
            "isBlackoutNotificationsEnabled".into(),
            PyValue::Bool(enabled),
        );
        body.insert("notSendAtNight".into(), PyValue::Bool(!at_night));
        let path = "notification-service/notifications/settings";
        self.request("PUT", path, Some(PyValue::Dict(body)), None)
            .await
    }

    /// `get_notification_settings()`.
    pub async fn get_notification_settings(&self) -> Outcome<PyValue, H::Error> {
        self.call("GET", "notification-service/notifications/settings")
            .await
    }

    /// `get_notifications_list(limit=50, offset=0)`.
    pub async fn get_notifications_list(
        &self,
        limit: i64,
        offset: i64,
    ) -> Outcome<PyValue, H::Error> {
        let params = vec![("limit", int(limit)), ("offset", int(offset))];
        self.get_with("notification-service/v2/notifications/", params)
            .await
    }

    /// `get_notification_details(notification_id)`.
    pub async fn get_notification_details(
        &self,
        id: impl std::fmt::Display,
    ) -> Outcome<PyValue, H::Error> {
        self.call(
            "GET",
            &format!("notification-service/v2/notifications/{id}"),
        )
        .await
    }

    /// `get_notification_status(device_id=...)`.
    pub async fn get_notification_status(&self, device_id: &str) -> Outcome<PyValue, H::Error> {
        let params = vec![("deviceId", text(device_id))];
        self.get_with("notification-service/notifications/status", params)
            .await
    }

    /// `reset_notification_status()`.
    pub async fn reset_notification_status(&self) -> Outcome<PyValue, H::Error> {
        self.call("POST", "notification-service/notifications/reset-status")
            .await
    }

    /// `mark_notifications_received(ids, source="Push")`: `source` is `App` or `Push`.
    pub async fn mark_notifications_received(
        &self,
        ids: PyValue,
        source: &str,
    ) -> Outcome<PyValue, H::Error> {
        if source != "App" && source != "Push" {
            let message = "Некоректне джерело отримання сповіщень";
            return Err(Failure::Py(PyError::new("ValueError", message)));
        }
        let body = vec![("ids", ids), ("source", text(source))];
        self.post_json("notification-service/notifications/mark-received", body)
            .await
    }

    /// `get_account_notifications()`.
    pub async fn get_account_notifications(&self) -> Outcome<PyValue, H::Error> {
        self.call("GET", "notification-service/v2/account-notifications/")
            .await
    }

    /// `mark_notification_read(notification_id)`.
    pub async fn mark_notification_read(
        &self,
        id: impl std::fmt::Display,
    ) -> Outcome<PyValue, H::Error> {
        self.call(
            "PUT",
            &format!("notification-service/notifications/{id}/read"),
        )
        .await
    }

    /// `get_addresses()`.
    pub async fn get_addresses(&self) -> Outcome<PyValue, H::Error> {
        self.call("GET", "blackout-service/shutdowns/addresses")
            .await
    }

    fn address_body(ids: [i64; 5]) -> Option<PyValue> {
        let names = ["regionId", "dsoId", "cityId", "streetId", "houseId"];
        Some(PyValue::Dict(
            names
                .iter()
                .zip(ids)
                .map(|(k, v)| (k.to_string(), int(v)))
                .collect(),
        ))
    }

    /// `save_address(region_id=..., dso_id=..., city_id=..., street_id=..., house_id=...)`
    /// (`ids` in that order).
    pub async fn save_address(&self, ids: [i64; 5]) -> Outcome<PyValue, H::Error> {
        let path = "blackout-service/shutdowns/addresses/v2";
        self.request("POST", path, Self::address_body(ids), None)
            .await
    }

    /// `update_address(address_id, region_id=..., ...)`.
    pub async fn update_address(
        &self,
        address_id: impl std::fmt::Display,
        ids: [i64; 5],
    ) -> Outcome<PyValue, H::Error> {
        let path = format!("blackout-service/shutdowns/addresses/v2/{address_id}");
        self.request("PUT", &path, Self::address_body(ids), None)
            .await
    }

    /// `delete_address(address_id)`.
    pub async fn delete_address(
        &self,
        address_id: impl std::fmt::Display,
    ) -> Outcome<PyValue, H::Error> {
        self.call(
            "DELETE",
            &format!("blackout-service/shutdowns/addresses/{address_id}"),
        )
        .await
    }

    /// `get_planned_outages(address_id)`.
    pub async fn get_planned_outages(
        &self,
        address_id: impl std::fmt::Display,
    ) -> Outcome<PyValue, H::Error> {
        let path = format!("blackout-service/shutdowns/addresses/{address_id}/planned-outages");
        self.call("GET", &path).await
    }

    /// `get_current_slots()`.
    pub async fn get_current_slots(&self) -> Outcome<PyValue, H::Error> {
        self.call("GET", "blackout-service/shutdowns/addresses/current-slots")
            .await
    }

    /// `get_regions()`.
    pub async fn get_regions(&self) -> Outcome<PyValue, H::Error> {
        self.call(
            "GET",
            "blackout-service/public/shutdowns/addresses/v2/regions",
        )
        .await
    }

    /// `get_probable_outages(region_id=None, dso_id=None, group=None, subgroup=None)`: the
    /// given ones as the query.
    pub async fn get_probable_outages(
        &self,
        region_id: Option<i64>,
        dso_id: Option<i64>,
        group: Option<&str>,
        subgroup: Option<&str>,
    ) -> Outcome<PyValue, H::Error> {
        let params = [
            ("regionId", region_id.map(int)),
            ("dsoId", dso_id.map(int)),
            ("group", group.map(text)),
            ("subgroup", subgroup.map(text)),
        ];
        let params = params
            .into_iter()
            .filter_map(|(k, v)| v.map(|v| (k, v)))
            .collect();
        self.get_with("blackout-service/public/shutdowns/probable-outages", params)
            .await
    }

    /// `search_cities(region_id=..., dso_id=...)`.
    pub async fn search_cities(&self, region_id: i64, dso_id: i64) -> Outcome<PyValue, H::Error> {
        let params = vec![("regionId", int(region_id)), ("dsoId", int(dso_id))];
        self.get_with(
            "blackout-service/public/shutdowns/addresses/v2/cities",
            params,
        )
        .await
    }

    /// `search_streets(region_id=..., dso_id=..., city_id=...)`.
    pub async fn search_streets(
        &self,
        region_id: i64,
        dso_id: i64,
        city_id: i64,
    ) -> Outcome<PyValue, H::Error> {
        let params = vec![
            ("regionId", int(region_id)),
            ("dsoId", int(dso_id)),
            ("cityId", int(city_id)),
        ];
        self.get_with(
            "blackout-service/public/shutdowns/addresses/v2/streets",
            params,
        )
        .await
    }

    /// `search_houses(region_id=..., dso_id=..., city_id=..., street_id=...)`.
    pub async fn search_houses(
        &self,
        region_id: i64,
        dso_id: i64,
        city_id: i64,
        street_id: i64,
    ) -> Outcome<PyValue, H::Error> {
        let params = vec![
            ("regionId", int(region_id)),
            ("dsoId", int(dso_id)),
            ("cityId", int(city_id)),
            ("streetId", int(street_id)),
        ];
        self.get_with(
            "blackout-service/public/shutdowns/addresses/v2/houses",
            params,
        )
        .await
    }
}

fn get_in(map: &IndexMap<String, PyValue>, key: &str) -> PyValue {
    map.get(key).cloned().unwrap_or(PyValue::Null)
}

fn authorization(headers: &[(String, String)]) -> Option<&str> {
    headers
        .iter()
        .find(|(k, _)| k == "Authorization")
        .map(|(_, v)| v.as_str())
}

/// `_store_token(payload)`: the six token fields (`None` when missing).
fn stored_token(payload: &IndexMap<String, PyValue>) -> IndexMap<String, PyValue> {
    [
        "access_token",
        "refresh_token",
        "token_type",
        "scope",
        "expires_in",
        "id_token",
    ]
    .iter()
    .map(|k| (k.to_string(), get_in(payload, k)))
    .collect()
}

/// A token response: `YasnoAuthError` for an error status (`<what>: <status>: <message>`) or
/// a payload without `access_token` (`missing`).
fn token_payload<E>(
    resp: &YasnoResponse,
    what: &str,
    missing: &str,
) -> Result<IndexMap<String, PyValue>, Failure<E>> {
    if resp.status >= 400 {
        let payload = PyValue::Dict(response_dict(resp)?);
        let found = or(get(&payload, "error_description"), get(&payload, "error"));
        let message = if found.truthy() {
            found.py_str()
        } else {
            head(&response_text(&resp.headers, &resp.content)?, 300).to_string()
        };
        return Err(auth_error(&format!("{what}: {}: {message}", resp.status)));
    }
    let payload = response_dict(resp)?;
    if !get_in(&payload, "access_token").truthy() {
        return Err(auth_error(missing));
    }
    Ok(payload)
}

/// httpx's `TypeError` for a URL that is not a str.
fn url_type_error(url: &PyValue) -> PyError {
    PyError::new(
        "TypeError",
        format!(
            "Invalid type for url.  Expected str or httpx.URL, got <class '{}'>: {}",
            url.type_name(),
            url.repr()
        ),
    )
}
