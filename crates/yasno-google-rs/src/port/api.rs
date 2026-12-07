//! The typed Rust API of `yasno_google.py` (GLOSSARY: YASNO, module `yasno`). The Google FCM
//! machinery it shares line for line with `kd_google.py` (protobuf, checkin, register3, the MCS
//! session) is the support crate `google-fcm` (rust/google-fcm), re-exported here; this module
//! adds the YASNO constants, the clock and random generator the original reads (pinned while
//! rust-anything records or diffs), the YASNO `classify_push`, and the original's network
//! functions bound to them. [`state`] runs `register_device` on the state dict the service keeps.

use std::sync::OnceLock;
use std::time::Duration;

pub use google_fcm::*;
use indexmap::IndexMap;
use py_value::{PyInt, PyValue};

/// `register_device` and the push dict on the state dict `app/yasno_service.py` keeps.
pub mod state;

pub const APP_PACKAGE: &str = "com.dsolutions.yasnomobile";
/// `gcm_defaultSenderId` of the APK.
pub const SENDER_ID: &str = "514551328204";
/// `BuildConfig.VERSION_CODE`.
pub const APP_VER: &str = "465441";
/// GmsCore version (Pixel 6).
pub const GMS_VER: &str = "240830037";
/// SHA-1 of the APK signature (APK Signing Block v2), lowercase hex.
pub const CERT_SHA1_HEX: &str = "470fa2b4ae81cd56ecbcda9735803434cec591fa";

/// The YASNO app.
pub const YASNO: App = App {
    package: APP_PACKAGE,
    sender_id: SENDER_ID,
    app_ver: APP_VER,
    gms_ver: GMS_VER,
    cert_sha1: CERT_SHA1_HEX,
};

/// The class of the original's registration and session failures (`YasnoError(RuntimeError)`):
/// `RegisterError::Google` and `ListenError::Google` carry its message.
pub const YASNO_ERROR: &str = "YasnoError";

/// The logger of the original (`logging.getLogger("dtek.yasno_google")`).
pub const LOG_TARGET: &str = "dtek.yasno_google";

/// `random.randrange(n)`: the pinned generator while rust-anything records or diffs
/// (`RUST_ANYTHING_SEED`), the operating system's generator otherwise.
pub fn randbelow(n: u64) -> u64 {
    if std::env::var_os("RUST_ANYTHING_SEED").is_some() {
        super::pinned::randbelow(n)
    } else {
        os_randbelow(n)
    }
}

/// `time.time()` (pinned while rust-anything records or diffs).
pub fn now_secs() -> f64 {
    super::pinned::now_secs()
}

/// The clock and random generator of this module.
pub fn env() -> Env {
    Env {
        now_secs,
        randbelow,
    }
}

/// `checkin_body(android_id, sec_token, digest)` with the clock and the random generator.
pub fn checkin_body_now(
    android_id: Option<u64>,
    sec_token: Option<u64>,
    digest: Option<&str>,
) -> Vec<u8> {
    let now_ms = (now_secs() * 1000.0) as u64;
    checkin_body(
        &YASNO,
        android_id,
        sec_token,
        digest.map(str::as_bytes),
        now_ms,
        randbelow,
    )
}

/// `register3_form(android_id, cert_sha1)`: `cert_sha1.lower()` as CPython lowercases it.
pub fn register3_form(
    android_id: impl std::fmt::Display,
    cert_sha1: &str,
) -> Vec<(&'static str, String)> {
    google_fcm::register3_form(&YASNO, android_id, &py_case::lower(cert_sha1))
}

/// `checkin(http, android_id, sec_token, digest)`.
pub async fn checkin<H: GoogleHttp>(
    http: &H,
    android_id: Option<u64>,
    sec_token: Option<u64>,
    digest: Option<&str>,
) -> Result<CheckinResponse, RegisterError<H::Error>> {
    google_fcm::checkin(http, &YASNO, &env(), android_id, sec_token, digest).await
}

/// `register3(http, android_id, sec_token, cert_sha1)` (`cert_sha1.lower()` as CPython
/// lowercases it).
pub async fn register3<H: GoogleHttp>(
    http: &H,
    android_id: u64,
    sec_token: u64,
    cert_sha1: &str,
) -> Result<String, RegisterError<H::Error>> {
    let cert = py_case::lower(cert_sha1);
    google_fcm::register3(http, &YASNO, android_id, sec_token, &cert).await
}

/// `register_device(http, state, cert_sha1=, sleep=, attempts=)` (`attempts` defaults to 4).
pub async fn register_device<H: GoogleHttp>(
    http: &H,
    state: &mut GoogleState,
    cert_sha1: Option<&str>,
    sleep: impl AsyncFnMut(f64),
    attempts: u32,
) -> Result<(), RegisterError<H::Error>> {
    let cert = cert_sha1.map(py_case::lower);
    let cert = cert.as_deref();
    google_fcm::register_device(http, &YASNO, &env(), state, cert, sleep, attempts).await
}

/// `listen` on a connected stream, with this module's `classify_push` as the original runs it
/// in the listen task (`google_fcm::LISTEN_LEVELS`).
pub async fn listen_on<S, E>(
    stream: S,
    state: &mut GoogleState,
    on_push: impl AsyncFnMut(Push) -> Result<(), E>,
    stop: impl Fn() -> bool,
    timeout: Duration,
) -> Result<(), ListenError<E>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    listen_on_in(&env(), stream, state, on_push, stop, timeout).await
}

/// [`listen_on`] with the pushes' `received_at` read from `env` (rust/app's core mode: its clock,
/// ADR-020).
pub async fn listen_on_in<S, E>(
    env: &Env,
    stream: S,
    state: &mut GoogleState,
    on_push: impl AsyncFnMut(Push) -> Result<(), E>,
    stop: impl Fn() -> bool,
    timeout: Duration,
) -> Result<(), ListenError<E>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let now = env.now_secs;
    let classify = |m: &DataMessage| Ok(classify_push_in(m, LISTEN_LEVELS, now));
    google_fcm::listen_on(stream, state, classify, on_push, stop, timeout).await
}

/// `listen(state, on_push, stop, timeout=)` (`timeout` defaults to 30 s), classifying as
/// [`listen_on`] does.
pub async fn listen<E>(
    state: &mut GoogleState,
    on_push: impl AsyncFnMut(Push) -> Result<(), E>,
    stop: impl Fn() -> bool,
    timeout: Duration,
) -> Result<(), ListenError<E>> {
    let classify = |m: &DataMessage| Ok(classify_push_within(m, LISTEN_LEVELS));
    google_fcm::listen(state, classify, on_push, stop, timeout).await
}

// ---------- push classification ----------

/// The raw string literals `_OUTAGE_TEXT` is compiled from (`re.IGNORECASE`), in order; the
/// pattern is their concatenation. tests/api.rs checks each is in the original's source.
pub const OUTAGE_TEXT_PARTS: [&str; 8] = [
    r"\b(?:відключ\w*|вимкн\w*|отключ\w*|віднов\w*|восстанов\w*|припинен\w*)",
    r"\s+(?:подач\w*\s+)?(?:світл\w*|свет\w*|електр\w*|электр\w*)\b",
    r"|\b(?:світл\w*|свет\w*|електропостачан\w*|электроснабжен\w*|",
    r"електроенерг\w*|электроэнерг\w*)\s+(?:(?:було|буде|вже|знову|уже)\s+)?",
    r"(?:відключ\w*|вимкн\w*|отключ\w*|віднов\w*|увімкн\w*|восстанов\w*)\b",
    r"|\b(?:без|немає|нема|нет)\s+(?:світла|света|електропостачання|электроснабжения)\b",
    r"|\b(?:графік|график)\s+(?:погодинних\s+)?(?:відключ\w*|отключ\w*)\b",
    r"|\b(?:power|electricity)\s+(?:outage|cut|restored|restoration|interruption)\b",
];

/// `_OUTAGE_TEXT`: CPython's `re` semantics through py-re.
pub fn outage_text() -> &'static py_re::Regex {
    static RE: OnceLock<py_re::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // INFALLIBLE: a constant pattern, compiled by tests/api.rs.
        py_re::Regex::new(&OUTAGE_TEXT_PARTS.concat(), py_re::IGNORECASE)
            .unwrap_or_else(|e| unreachable!("_OUTAGE_TEXT: {e}"))
    })
}

/// `_OUTAGE_TEXT.search(text)` found something.
pub fn is_outage_text(text: &str) -> bool {
    outage_text().search(text).is_some()
}

/// A value of a push data dict as `classify_push` uses it: `is None`, `bool()`, `str()`,
/// `isinstance(x, str)`, `isinstance(x, list)` and `int(x)`.
pub trait PyData: Sized {
    fn is_none(&self) -> bool;
    fn truthy(&self) -> bool;
    fn py_str(&self) -> String;
    fn text(&self) -> Option<&str>;
    fn list(&self) -> Option<Vec<&Self>>;
    /// `int(x)`; `None` where it raises `TypeError`, `ValueError` or `OverflowError`.
    fn int(&self) -> Option<PyInt>;
}

impl PyData for PyValue {
    fn is_none(&self) -> bool {
        matches!(self, PyValue::Null)
    }
    fn truthy(&self) -> bool {
        PyValue::truthy(self)
    }
    fn py_str(&self) -> String {
        PyValue::py_str(self)
    }
    fn text(&self) -> Option<&str> {
        match self {
            PyValue::Str(s) => Some(s),
            _ => None,
        }
    }
    fn list(&self) -> Option<Vec<&Self>> {
        match self {
            PyValue::List(items) => Some(items.iter().collect()),
            _ => None,
        }
    }
    fn int(&self) -> Option<PyInt> {
        self.py_int().ok()
    }
}

/// The app data of an MCS push: every value is a `str`.
impl PyData for String {
    fn is_none(&self) -> bool {
        false
    }
    fn truthy(&self) -> bool {
        !self.is_empty()
    }
    fn py_str(&self) -> String {
        self.clone()
    }
    fn text(&self) -> Option<&str> {
        Some(self)
    }
    fn list(&self) -> Option<Vec<&Self>> {
        None
    }
    fn int(&self) -> Option<PyInt> {
        py_text::parse_int(self).ok()
    }
}

/// `_safe(data, key)` of a value: `str(v).strip()`, `None` for `None` or empty text.
pub fn safe_text<T: PyData>(value: &T) -> Option<String> {
    if value.is_none() {
        return None;
    }
    let shown = value.py_str();
    let stripped = py_text::strip(&shown);
    (!stripped.is_empty()).then(|| stripped.to_string())
}

/// `int(account)` of each item that is not `None`, skipping the ones `int()` refuses.
fn ints<'a, T: PyData + 'a>(items: impl IntoIterator<Item = &'a T>) -> Vec<PyInt> {
    let items = items.into_iter().filter(|item| !item.is_none());
    items.filter_map(PyData::int).collect()
}

/// What `classify_push` reads from the push data (the YASNO app's `YasnoMessagingService`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushView {
    /// `system_message`, `user_message` or `unknown`.
    pub kind: &'static str,
    /// `type`.
    pub ptype: Option<String>,
    pub navigation_type: Option<String>,
    /// `data["title"]`, else `title` of the `notification` JSON, else a default text.
    pub title: String,
    pub body: Option<String>,
    /// A `UserMessage` whose title or body matches `_OUTAGE_TEXT` (also `outage_inferred`;
    /// `outage_source` is `"text"` then).
    pub is_outage: bool,
    pub account_id: Option<PyInt>,
    pub account_ids: Option<Vec<PyInt>>,
    pub account_region: Option<String>,
    pub last_meter_readings: Option<String>,
}

impl PushView {
    /// `outage_source`.
    pub fn outage_source(&self) -> Option<&'static str> {
        self.is_outage.then_some("text")
    }
}

/// `-2**63 <= n < 2**63`: an `accountId` SQLite INTEGER holds (else the original makes it `None`).
fn fits_i64(n: &PyInt) -> bool {
    match n {
        PyInt::Small(_) => true,
        PyInt::Big(text) => text.parse::<i64>().is_ok(),
    }
}

/// `classify_push`'s reading of the data dict `get` looks keys up in. The `notification` JSON is
/// read by `_push_note` (`google_fcm::push_note`), the `accountIds` JSON by
/// `google_fcm::loads_masked`: since commit e30f6d6 neither fails, nor does this. Called from
/// Python code (`google_fcm::DIRECT_LEVELS`).
pub fn classify<'a, T: PyData + 'a>(get: impl Fn(&str) -> Option<&'a T>) -> PushView {
    classify_within(get, DIRECT_LEVELS)
}

/// [`classify`] where `json.loads` has `levels` C recursion levels left: a deeper
/// `notification` or `accountIds` JSON is `None` (`google_fcm::LISTEN_LEVELS` in the listen task).
pub fn classify_within<'a, T: PyData + 'a>(
    get: impl Fn(&str) -> Option<&'a T>,
    levels: usize,
) -> PushView {
    let safe = |key: &str| get(key).and_then(safe_text);
    let ptype = safe("type");
    let kind = match ptype.as_deref() {
        Some("SystemMessage") => "system_message",
        Some("UserMessage") => "user_message",
        _ => "unknown",
    };
    let navigation_type = safe("navigationType");
    let (mut title, mut body) = (safe("title"), safe("body"));
    if title.is_none() || body.is_none() {
        let note = get("notification").filter(|v| v.truthy());
        let text = note.map_or_else(String::new, PyData::py_str);
        if let Some(PyValue::Dict(note)) = push_note_within(&text, levels).as_ref() {
            title = title.or_else(|| note.get("title").and_then(safe_text));
            body = body.or_else(|| note.get("body").and_then(safe_text));
        }
    }
    let user = ptype.as_deref() == Some("UserMessage");
    let is_outage = user
        && [&title, &body]
            .iter()
            .any(|p| p.as_deref().is_some_and(is_outage_text));
    let title = title.unwrap_or_else(|| {
        let default = if is_outage {
            "Відключення електроенергії"
        } else {
            "Сповіщення"
        };
        default.to_string()
    });
    let account_id = safe("accountId").and_then(|id| py_text::parse_int(&id).ok());
    let raw = get("accountIds");
    let account_ids = match raw.and_then(PyData::text) {
        Some(text) => loads_masked_within(text, levels).and_then(|v| v.list().map(ints)),
        None => raw.and_then(PyData::list).map(ints),
    };
    PushView {
        kind,
        ptype,
        navigation_type,
        title,
        body,
        is_outage,
        account_id: account_id.filter(fits_i64),
        account_ids,
        account_region: safe("accountRegion"),
        last_meter_readings: safe("lastMeterReadings"),
    }
}

/// `classify_push({"data": data})` for a data dict of Python values (what the service passes
/// for notification details).
pub fn classify_data(data: &IndexMap<String, PyValue>) -> PushView {
    classify(|key| data.get(key))
}

/// `classify_push(message)` for a push parsed from MCS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Push {
    pub persistent_id: Option<String>,
    pub message_id: Option<String>,
    pub view: PushView,
    pub data: IndexMap<String, String>,
    pub from: Option<String>,
    /// `time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())`.
    pub received_at: String,
}

/// `classify_push(message)` called from Python code (`google_fcm::DIRECT_LEVELS`).
pub fn classify_push(message: &DataMessage) -> Push {
    classify_push_within(message, DIRECT_LEVELS)
}

/// `classify_push(message)` where `json.loads` has `levels` C recursion levels left.
pub fn classify_push_within(message: &DataMessage, levels: usize) -> Push {
    classify_push_in(message, levels, now_secs)
}

/// [`classify_push_within`] with `received_at` read from `now`.
pub fn classify_push_in(message: &DataMessage, levels: usize, now: fn() -> f64) -> Push {
    let view = classify_within(|key| message.data.get(key), levels);
    Push {
        persistent_id: message.get("persistent_id").map(Into::into),
        message_id: message.get("message_id").map(Into::into),
        view,
        data: message.data.clone(),
        from: message.get("from").map(Into::into),
        received_at: utc_timestamp(now()),
    }
}
