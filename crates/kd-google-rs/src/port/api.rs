//! The typed Rust API of `kd_google.py` (GLOSSARY: KD / Kyiv Digital, module `kd`). The Google
//! FCM machinery it shares with `yasno_google.py` (protobuf, checkin, register3, the MCS
//! session) is the support crate `google-fcm` (rust/google-fcm), re-exported here; this module
//! adds the Kyiv Digital constants, the clock and random generator the original reads (pinned
//! while rust-anything records or diffs), the Kyiv Digital `classify_push`, and the original's
//! network functions bound to them.

use std::time::Duration;

pub use google_fcm::*;
use indexmap::IndexMap;
use py_json::JsonError;
use py_value::PyValue;

/// `register_device` and the push dict on the state dict `app/kd_service.py` keeps.
pub mod state;

pub const APP_PACKAGE: &str = "com.kyivdigital";
/// `gcm_defaultSenderId` of the APK.
pub const SENDER_ID: &str = "1068065798019";
/// `BuildConfig.VERSION_CODE`.
pub const APP_VER: &str = "891";
/// GmsCore version of a Pixel 6.
pub const GMS_VER: &str = "240830037";
/// SHA-1 of the APK signature (APK Signing Block v2), lowercase hex.
pub const CERT_SHA1_HEX: &str = "923e7fb2c50b68883a111b3bbe274281559ed233";

/// The Kyiv Digital app.
pub const KD: App = App {
    package: APP_PACKAGE,
    sender_id: SENDER_ID,
    app_ver: APP_VER,
    gms_ver: GMS_VER,
    cert_sha1: CERT_SHA1_HEX,
};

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
        &KD,
        android_id,
        sec_token,
        digest.map(str::as_bytes),
        now_ms,
        randbelow,
    )
}

/// `register3_form(android_id, cert_sha1)`.
pub fn register3_form(
    android_id: impl std::fmt::Display,
    cert_sha1: &str,
) -> Vec<(&'static str, String)> {
    google_fcm::register3_form(&KD, android_id, cert_sha1)
}

/// `checkin(http, android_id, sec_token, digest)`.
pub async fn checkin<H: GoogleHttp>(
    http: &H,
    android_id: Option<u64>,
    sec_token: Option<u64>,
    digest: Option<&str>,
) -> Result<CheckinResponse, RegisterError<H::Error>> {
    google_fcm::checkin(http, &KD, &env(), android_id, sec_token, digest).await
}

/// `register3(http, android_id, sec_token, cert_sha1)`.
pub async fn register3<H: GoogleHttp>(
    http: &H,
    android_id: u64,
    sec_token: u64,
    cert_sha1: &str,
) -> Result<String, RegisterError<H::Error>> {
    google_fcm::register3(http, &KD, android_id, sec_token, cert_sha1).await
}

/// `register_device(http, state, cert_sha1=, sleep=, attempts=)` (`attempts` defaults to 4).
pub async fn register_device<H: GoogleHttp>(
    http: &H,
    state: &mut GoogleState,
    cert_sha1: Option<&str>,
    sleep: impl AsyncFnMut(f64),
    attempts: u32,
) -> Result<(), RegisterError<H::Error>> {
    google_fcm::register_device(http, &KD, &env(), state, cert_sha1, sleep, attempts).await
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
    let classify = |m: &DataMessage| classify_push_in(m, LISTEN_LEVELS, now);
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
    let classify = |m: &DataMessage| classify_push_within(m, LISTEN_LEVELS);
    google_fcm::listen(state, classify, on_push, stop, timeout).await
}

// ---------- push classification ----------

/// The `kind` of a push (the app's `PushFirebaseMessagingService`). `dtek_type` is
/// `str(data["dtek_type"])` when that value is truthy; `event_trigger_id` is
/// `str(data.get("event_trigger_id") or "")`.
pub fn push_kind(
    air_alert: bool,
    topic: bool,
    dtek_alert: bool,
    dtek_type: Option<&str>,
    event_trigger_id: &str,
) -> String {
    if air_alert || topic {
        "air_alert".into()
    } else if dtek_alert && dtek_type == Some("blackout") {
        "blackout".into()
    } else if dtek_type == Some("widget") {
        "dtek_widget".into()
    } else if let Some(t) = dtek_type {
        format!("dtek_{t}")
    } else if event_trigger_id.starts_with("dtek") {
        "dtek_schedule".into()
    } else {
        "other".into()
    }
}

/// `_push_note(notification)` when it is a JSON object (key order kept); `None` for any other
/// value, or where the original's `_push_note` gives `None` (`ValueError`, `RecursionError`, a
/// lone surrogate in the decoded value: `google_fcm::push_note`). Never an error since commit
/// e30f6d6; the `Result` stays for the callers.
pub fn notification_note(text: &str) -> Result<Option<IndexMap<String, PyValue>>, JsonError> {
    notification_note_within(text, DIRECT_LEVELS)
}

/// [`notification_note`] where `json.loads` has `levels` C recursion levels left
/// (`google_fcm::push_note_within`).
pub fn notification_note_within(
    text: &str,
    levels: usize,
) -> Result<Option<IndexMap<String, PyValue>>, JsonError> {
    Ok(push_note_within(text, levels).and_then(|value| value.into_dict().ok()))
}

/// `classify_push(message)` for a parsed push: the Kyiv Digital view of it.
#[derive(Clone, Debug, PartialEq)]
pub struct Push {
    pub kind: String,
    pub persistent_id: Option<String>,
    pub aoid: Option<String>,
    /// `data["title"]`, else `title` of the `notification` JSON when it is a str.
    pub title: Option<PyValue>,
    /// `data["description"]`, else `body` of the `notification` JSON when it is a str.
    pub description: Option<PyValue>,
    pub data: IndexMap<String, String>,
    pub from: Option<String>,
    pub received_at: String,
}

/// Fills `title` and `description` from the `notification` JSON when either is missing
/// (`title = title or note.get("title")`, `description = description or note.get("body")`),
/// taking only a str from the note: any other JSON value gives `None` (commit b3fc92c).
pub fn fill_from_note(
    title: Option<PyValue>,
    description: Option<PyValue>,
    notification: &str,
) -> Result<(Option<PyValue>, Option<PyValue>), JsonError> {
    fill_from_note_within(title, description, notification, DIRECT_LEVELS)
}

/// [`fill_from_note`] where `json.loads` has `levels` C recursion levels left.
pub fn fill_from_note_within(
    title: Option<PyValue>,
    description: Option<PyValue>,
    notification: &str,
    levels: usize,
) -> Result<(Option<PyValue>, Option<PyValue>), JsonError> {
    let truthy = |v: &Option<PyValue>| v.as_ref().is_some_and(PyValue::truthy);
    if truthy(&title) && truthy(&description) {
        return Ok((title, description));
    }
    let Some(note) = notification_note_within(notification, levels)? else {
        return Ok((title, description));
    };
    let or_note = |v: Option<PyValue>, key: &str| {
        if truthy(&v) { v } else { note_text(&note, key) }
    };
    Ok((or_note(title, "title"), or_note(description, "body")))
}

/// `note.get(key) if isinstance(note.get(key), str) else None`: a list, dict or int past
/// SQLite INTEGER would not bind in `KdStore.add_push`.
pub fn note_text(note: &IndexMap<String, PyValue>, key: &str) -> Option<PyValue> {
    note.get(key)
        .filter(|v| matches!(v, PyValue::Str(_)))
        .cloned()
}

/// `classify_push(message)` called from Python code (`google_fcm::DIRECT_LEVELS`).
pub fn classify_push(message: &DataMessage) -> Result<Push, JsonError> {
    classify_push_within(message, DIRECT_LEVELS)
}

/// `classify_push(message)` where `json.loads` has `levels` C recursion levels left: the
/// original's `_push_note` gives `None` for a deeper notification (`google_fcm::LISTEN_LEVELS`
/// in the listen task).
pub fn classify_push_within(message: &DataMessage, levels: usize) -> Result<Push, JsonError> {
    classify_push_in(message, levels, now_secs)
}

/// [`classify_push_within`] with `received_at` read from `now`.
pub fn classify_push_in(
    message: &DataMessage,
    levels: usize,
    now: fn() -> f64,
) -> Result<Push, JsonError> {
    let data = &message.data;
    let get = |k: &str| data.get(k).map(String::as_str);
    let dtek_type = get("dtek_type").filter(|t| !t.is_empty());
    let kind = push_kind(
        get("is_air_alert") == Some("true"),
        get("is_topic") == Some("true"),
        get("is_dtek_alert") == Some("true"),
        dtek_type,
        get("event_trigger_id").unwrap_or(""),
    );
    let text = |k: &str| get(k).map(|s| PyValue::Str(s.into()));
    let (title, description) = fill_from_note_within(
        text("title"),
        text("description"),
        get("notification").unwrap_or(""),
        levels,
    )?;
    Ok(Push {
        kind,
        persistent_id: message.get("persistent_id").map(Into::into),
        aoid: get("aoid").map(Into::into),
        title,
        description,
        data: data.clone(),
        from: message.get("from").map(Into::into),
        received_at: utc_timestamp(now()),
    })
}
