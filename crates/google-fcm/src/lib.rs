//! Google FCM emulation shared by the Kyiv Digital and YASNO units (`app/kd_google.py`,
//! `app/yasno_google.py`, which differ only in the app constants and in `classify_push`): the
//! hand-coded protobuf, the checkin, register3 and MCS message builders and parsers, and the
//! network flows in [`session`] (checkin, register3, `register_device`, the MCS session).
//!
//! Not a unit of the original: a support crate (rust/notes/unit-playbook.md, section 1). It is
//! proved through the units that use it: rust/kd-google-rs records the bridged functions with
//! rust-anything and compares the network flows with the original in its `tests/api.rs`.
//!
//! Python `int`s are unbounded: a decoded varint is a [`BigUint`], and the encoders take any
//! [`Varint`] (`u64`, [`BigUint`]). Bytes decode to text the way `bytes.decode(errors="replace")`
//! does.

#![forbid(unsafe_code)]

use std::fmt;

use indexmap::IndexMap;
pub use num_bigint::BigUint;
use num_traits::{ToPrimitive, Zero};

pub mod note;
pub mod session;
pub use note::{
    DIRECT_LEVELS, LISTEN_LEVELS, loads_masked, loads_masked_within, mask_lone_surrogates,
    push_note, push_note_within, scan_levels,
};
pub use session::*;

pub const CHECKIN_HOST: &str = "https://android.clients.google.com";
pub const MCS_HOST: &str = "mtalk.google.com";
pub const MCS_PORT: u16 = 5228;
pub const MCS_VERSION: u8 = 41;

pub const TAG_PING: u8 = 0;
pub const TAG_ACK: u8 = 1;
pub const TAG_LOGIN: u8 = 2;
pub const TAG_LOGIN_OK: u8 = 3;
pub const TAG_CLOSE: u8 = 4;
pub const TAG_IQ: u8 = 7;
pub const TAG_DATA: u8 = 8;

/// The app an emulated device registers for (the module constants of the original).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct App {
    /// `APP_PACKAGE`.
    pub package: &'static str,
    /// `SENDER_ID`: `gcm_defaultSenderId` of the APK.
    pub sender_id: &'static str,
    /// `APP_VER`: `BuildConfig.VERSION_CODE`.
    pub app_ver: &'static str,
    /// `GMS_VER`: the GmsCore version.
    pub gms_ver: &'static str,
    /// `CERT_SHA1_HEX`: SHA-1 of the APK signature, lowercase hex.
    pub cert_sha1: &'static str,
}

/// The clock and the random generator the original reads (`time.time()`, `random.randrange`).
#[derive(Clone, Copy, Debug)]
pub struct Env {
    pub now_secs: fn() -> f64,
    pub randbelow: fn(u64) -> u64,
}

impl Env {
    /// The system clock and the operating system's random generator.
    pub fn system() -> Self {
        Self {
            now_secs: system_now_secs,
            randbelow: os_randbelow,
        }
    }
}

/// `time.time()`.
pub fn system_now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// `random.randrange(n)` (CPython's `_randbelow`: draw `n.bit_length()` bits until below `n`)
/// on the operating system's generator; the clock's nanoseconds if that ever fails.
pub fn os_randbelow(n: u64) -> u64 {
    if n == 0 {
        return 0;
    }
    let k = 64 - n.leading_zeros();
    loop {
        let bits = getrandom::u64().unwrap_or_else(|_| (system_now_secs() * 1e9) as u64);
        let r = bits >> (64 - k);
        if r < n {
            return r;
        }
    }
}

// ---------- protobuf ----------

/// A non-negative Python `int` that `varint` encodes.
pub trait Varint {
    fn put_varint(&self, out: &mut Vec<u8>);
    fn is_zero(&self) -> bool;
}

impl Varint for u64 {
    fn put_varint(&self, out: &mut Vec<u8>) {
        let mut n = *self;
        loop {
            let b = (n & 0x7F) as u8;
            n >>= 7;
            out.push(b | if n != 0 { 0x80 } else { 0 });
            if n == 0 {
                return;
            }
        }
    }
    fn is_zero(&self) -> bool {
        *self == 0
    }
}

impl Varint for BigUint {
    fn put_varint(&self, out: &mut Vec<u8>) {
        let digits = self.to_radix_le(128);
        let last = digits.len() - 1;
        out.extend(
            digits
                .iter()
                .enumerate()
                .map(|(i, d)| d | if i < last { 0x80 } else { 0 }),
        );
    }
    fn is_zero(&self) -> bool {
        Zero::is_zero(self)
    }
}

impl<V: Varint + ?Sized> Varint for &V {
    fn put_varint(&self, out: &mut Vec<u8>) {
        (**self).put_varint(out);
    }
    fn is_zero(&self) -> bool {
        (**self).is_zero()
    }
}

/// `varint(n)`: base-128 little-endian groups, the high bit set on all but the last.
pub fn varint(n: impl Varint) -> Vec<u8> {
    let mut out = Vec::new();
    n.put_varint(&mut out);
    out
}

/// The original's `ValueError` text for a negative `varint` argument (`app/kd_google.py:49-50`
/// and `app/yasno_google.py`, since commit fa6843b; before, the loop never ended).
pub const NEGATIVE_VARINT: &str = "varint: від'ємне число не кодується";

/// `varint` of a negative int: the original raises `ValueError(NEGATIVE_VARINT)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NegativeVarint;

impl NegativeVarint {
    /// The Python exception class.
    pub fn class(self) -> &'static str {
        "ValueError"
    }
}

impl fmt::Display for NegativeVarint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(NEGATIVE_VARINT)
    }
}

impl std::error::Error for NegativeVarint {}

/// `varint(n)` of any Python int: [`NegativeVarint`] below zero, as the original raises.
pub fn varint_int(n: &num_bigint::BigInt) -> Result<Vec<u8>, NegativeVarint> {
    n.to_biguint().map(varint).ok_or(NegativeVarint)
}

fn key(field: u32, wire: u64) -> Vec<u8> {
    varint((u64::from(field) << 3) | wire)
}

/// `pvar(field, value)`: a varint field (wire 0).
pub fn pvar(field: u32, value: impl Varint) -> Vec<u8> {
    let mut out = key(field, 0);
    value.put_varint(&mut out);
    out
}

/// `pstr(field, value)`: a length-delimited field (wire 2); a `str` is its UTF-8 bytes.
pub fn pstr(field: u32, value: impl AsRef<[u8]>) -> Vec<u8> {
    let value = value.as_ref();
    let mut out = key(field, 2);
    (value.len() as u64).put_varint(&mut out);
    out.extend_from_slice(value);
    out
}

/// `pfixed64(field, value)`: a little-endian fixed64 field (wire 1).
pub fn pfixed64(field: u32, value: u64) -> Vec<u8> {
    let mut out = key(field, 1);
    out.extend_from_slice(&value.to_le_bytes());
    out
}

/// Why decoding failed, with the Python exception the original raises.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProtoError {
    /// `data[i]` past the end inside a varint: `IndexError`.
    Truncated,
    /// Wire type 3, 4, 6 or 7: `ValueError`.
    Wire(u8),
    /// `struct.unpack("<Q", ...)` of fewer than 8 bytes: `struct.error`.
    Unpack,
    /// `.decode()` called on a varint value: `AttributeError`.
    IntDecode,
}

impl ProtoError {
    /// The Python exception class name.
    pub fn class(&self) -> &'static str {
        match self {
            Self::Truncated => "IndexError",
            Self::Wire(_) => "ValueError",
            Self::Unpack => "error",
            Self::IntDecode => "AttributeError",
        }
    }
}

impl fmt::Display for ProtoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => write!(f, "{}: index out of range", self.class()),
            Self::Wire(w) => write!(f, "{}: protobuf wire {w} не підтримується", self.class()),
            Self::Unpack => write!(f, "{}: unpack requires a buffer of 8 bytes", self.class()),
            Self::IntDecode => {
                write!(
                    f,
                    "{}: 'int' object has no attribute 'decode'",
                    self.class()
                )
            }
        }
    }
}

impl std::error::Error for ProtoError {}

/// A field value: an int for wire 0, the bytes (possibly cut short at the end) otherwise.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldValue<'a> {
    Int(BigUint),
    Bytes(&'a [u8]),
}

impl<'a> FieldValue<'a> {
    /// `value.decode(errors="replace")`; an int has no `decode`.
    pub fn text(&self) -> Result<String, ProtoError> {
        match self {
            Self::Bytes(b) => Ok(String::from_utf8_lossy(b).into_owned()),
            Self::Int(_) => Err(ProtoError::IntDecode),
        }
    }
}

/// One `(field, wire, value)` tuple of `pdecode`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field<'a> {
    pub number: BigUint,
    pub wire: u8,
    pub value: FieldValue<'a>,
}

impl Field<'_> {
    /// `field == number`.
    pub fn is(&self, number: u32) -> bool {
        self.number.to_u32() == Some(number)
    }
}

/// `pdecode(data)`: the fields in order. Like the generator, it yields the fields before a
/// defect and then the error, once.
pub struct Pdecode<'a> {
    data: &'a [u8],
    i: usize,
    done: bool,
}

pub fn pdecode(data: &[u8]) -> Pdecode<'_> {
    Pdecode {
        data,
        i: 0,
        done: false,
    }
}

impl<'a> Pdecode<'a> {
    fn read_varint(&mut self) -> Result<BigUint, ProtoError> {
        let mut limbs: Vec<u32> = Vec::new();
        let mut acc: u64 = 0;
        let mut bits: u32 = 0;
        loop {
            let b = *self.data.get(self.i).ok_or(ProtoError::Truncated)?;
            self.i += 1;
            acc |= u64::from(b & 0x7F) << bits;
            bits += 7;
            if bits >= 32 {
                limbs.push(acc as u32);
                acc >>= 32;
                bits -= 32;
            }
            if b & 0x80 == 0 {
                if acc > 0 {
                    limbs.push(acc as u32);
                }
                return Ok(BigUint::new(limbs));
            }
        }
    }

    fn take(&mut self, n: usize) -> &'a [u8] {
        let start = self.i.min(self.data.len());
        let end = self.i.saturating_add(n).min(self.data.len());
        self.i = self.i.saturating_add(n);
        &self.data[start..end]
    }

    fn field(&mut self) -> Result<Field<'a>, ProtoError> {
        let key = self.read_varint()?;
        let wire = (&key & BigUint::from(7u8)).to_u8().unwrap_or(0);
        let number = key >> 3;
        let value = match wire {
            0 => FieldValue::Int(self.read_varint()?),
            2 => {
                let len = self.read_varint()?.to_usize().unwrap_or(usize::MAX);
                FieldValue::Bytes(self.take(len))
            }
            5 => FieldValue::Bytes(self.take(4)),
            1 => FieldValue::Bytes(self.take(8)),
            other => return Err(ProtoError::Wire(other)),
        };
        Ok(Field {
            number,
            wire,
            value,
        })
    }
}

impl<'a> Iterator for Pdecode<'a> {
    type Item = Result<Field<'a>, ProtoError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done || self.i >= self.data.len() {
            return None;
        }
        let item = self.field();
        self.done = item.is_err();
        Some(item)
    }
}

/// `struct.unpack("<Q", value)[0]`: exactly eight bytes.
fn fixed64(value: &FieldValue<'_>) -> Result<u64, ProtoError> {
    match value {
        FieldValue::Bytes(b) => (*b)
            .try_into()
            .map(u64::from_le_bytes)
            .map_err(|_| ProtoError::Unpack),
        FieldValue::Int(_) => Err(ProtoError::Unpack),
    }
}

const BUILD_FINGERPRINT: &str =
    "Google/oriole/oriole:14/AP1A.240505.004/11583682:user/release-keys";
/// `feats` and `libs` of the device configuration, space-separated.
const FEATURES: &str = "android.hardware.camera.any android.hardware.camera.front android.hardware.faketouch android.hardware.location android.hardware.location.gps android.hardware.location.network android.hardware.microphone android.hardware.screen.portrait android.hardware.sensor.accelerometer android.hardware.touchscreen android.hardware.wifi android.software.app_widgets android.software.backup android.software.webview org.khronos.opengles-3.2";
const LIBS: &str = "com.android.location.provider com.android.media.remotedisplay com.android.mediadrm.signer com.google.android.widevine javax.obex";

/// `checkin_body(android_id, sec_token, digest)`: the `AndroidCheckinRequest` (microG's wire
/// format). A zero `android_id` or `sec_token` and an empty `digest` count as absent, as in
/// Python. `now_ms` is `int(time.time() * 1000)`; `randbelow(n)` is `random.randrange(n)`.
pub fn checkin_body<V: Varint>(
    app: &App,
    android_id: Option<V>,
    sec_token: Option<u64>,
    digest: Option<&[u8]>,
    now_ms: u64,
    mut randbelow: impl FnMut(u64) -> u64,
) -> Vec<u8> {
    let android_id = android_id.filter(|a| !a.is_zero());
    // INFALLIBLE: `int(GMS_VER)` of a constant of digits.
    let gms_ver: u64 = app.gms_ver.parse().unwrap_or_default();
    let build = [
        pstr(1, BUILD_FINGERPRINT),
        pstr(2, "oriole"),
        pstr(3, "Google"),
        pstr(4, "g5300-103181"),
        pstr(5, "unknown"),
        pstr(6, "android-google"),
        pvar(7, 1_714_376_877u64),
        pvar(8, gms_ver),
        pstr(9, "oriole"),
        pvar(10, 34u64),
        pstr(11, "Pixel 6"),
        pstr(12, "Google"),
        pstr(13, "oriole"),
        pvar(14, 0u64),
    ]
    .concat();
    let checkin = [
        pstr(1, build),
        pvar(2, 0u64),
        pstr(3, [pstr(1, "event_log_start"), pvar(3, now_ms)].concat()),
        pstr(8, "WIFI::"),
        pvar(9, 0u64),
    ]
    .concat();
    let mut body = pstr(4, checkin);
    let fragment = u64::from(android_id.is_some());
    if let Some(android_id) = &android_id {
        body = [pvar(2, android_id), body].concat();
        let mut devcfg = [
            (1, 3u64),
            (2, 1),
            (3, 1),
            (4, 3),
            (5, 0),
            (6, 0),
            (7, 420),
            (8, 196_610),
        ]
        .iter()
        .flat_map(|&(f, v)| pvar(f, v))
        .collect::<Vec<u8>>();
        devcfg.extend(LIBS.split(' ').flat_map(|s| pstr(9, s)));
        devcfg.extend(FEATURES.split(' ').flat_map(|s| pstr(10, s)));
        for abi in ["arm64-v8a", "armeabi-v7a", "armeabi"] {
            devcfg.extend(pstr(11, abi));
        }
        devcfg.extend(
            [
                pvar(12, 1080u64),
                pvar(13, 2400u64),
                pstr(14, "uk-UA"),
                pstr(14, "en-US"),
            ]
            .concat(),
        );
        body.extend(pstr(18, devcfg));
    } else {
        let mac = format!("{:012x}", randbelow(1 << 48));
        body = [pstr(9, mac), pstr(19, "wifi"), body].concat();
    }
    if let Some(digest) = digest.filter(|d| !d.is_empty()) {
        body = [pstr(3, digest), body].concat();
    }
    let logging_id = randbelow(1 << 62);
    let serial = format!("{:08x}", randbelow(1 << 32));
    body.extend(
        [
            pstr(6, "uk_UA"),
            pvar(7, logging_id),
            pstr(12, "Europe/Kyiv"),
            pstr(15, "--no-output--"),
            pstr(16, serial),
            pvar(14, 3u64),
            pvar(20, fragment),
            pvar(22, 0u64),
        ]
        .concat(),
    );
    if let Some(sec_token) = sec_token.filter(|t| *t != 0) {
        body.extend(pfixed64(13, sec_token));
    }
    body
}

/// A field of `AndroidCheckinResponse` that `parse_checkin_response` keeps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckinField {
    /// Field 7 (fixed64).
    AndroidId(u64),
    /// Field 8 (fixed64).
    SecurityToken(u64),
    /// Field 4 (bytes, decoded with replacement).
    Digest(String),
}

impl CheckinField {
    pub fn key(&self) -> &'static str {
        match self {
            Self::AndroidId(_) => "android_id",
            Self::SecurityToken(_) => "security_token",
            Self::Digest(_) => "digest",
        }
    }
}

/// The fields of a checkin response in order (a later one replaces an earlier one).
pub fn checkin_fields(data: &[u8]) -> Result<Vec<CheckinField>, ProtoError> {
    let mut out = Vec::new();
    for field in pdecode(data) {
        let field = field?;
        match (field.number.to_u32(), field.wire) {
            (Some(7), 1) => out.push(CheckinField::AndroidId(fixed64(&field.value)?)),
            (Some(8), 1) => out.push(CheckinField::SecurityToken(fixed64(&field.value)?)),
            (Some(4), 2) => out.push(CheckinField::Digest(field.value.text()?)),
            _ => {}
        }
    }
    Ok(out)
}

/// `parse_checkin_response(data)`: android_id, security_token and digest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckinResponse {
    pub android_id: Option<u64>,
    pub security_token: Option<u64>,
    pub digest: Option<String>,
}

pub fn parse_checkin_response(data: &[u8]) -> Result<CheckinResponse, ProtoError> {
    let mut out = CheckinResponse::default();
    for field in checkin_fields(data)? {
        match field {
            CheckinField::AndroidId(v) => out.android_id = Some(v),
            CheckinField::SecurityToken(v) => out.security_token = Some(v),
            CheckinField::Digest(v) => out.digest = Some(v),
        }
    }
    Ok(out)
}

// ---------- register3 ----------

/// `register3_form(android_id, cert_sha1)`: the c2dm/register3 form, in the original's order.
pub fn register3_form(
    app: &App,
    android_id: impl fmt::Display,
    cert_sha1: &str,
) -> Vec<(&'static str, String)> {
    let fields = [
        ("app", app.package.to_string()),
        ("device", android_id.to_string()),
        ("cert", cert_sha1.to_lowercase()),
        ("X-subtype", app.sender_id.into()),
        ("X-scope", "GCM".into()),
        ("X-osv", "34".into()),
        ("X-app_ver", app.app_ver.into()),
        ("X-gmsv", app.gms_ver.into()),
        ("X-cliv", "iid-token".into()),
        ("sender", app.sender_id.into()),
        ("app_ver", app.app_ver.into()),
        ("gcm_ver", app.gms_ver.into()),
        ("lang", "uk".into()),
    ];
    fields.into()
}

// ---------- MCS ----------

/// `login_body(state, received_pids)` from the text the original formats: `user` is
/// `str(android_id)`, `device_hex` is `f"{android_id:x}"`, `auth_token` is
/// `str(security_token)`. Returns the whole `LoginRequest` frame.
pub fn login_frame(
    user: &str,
    auth_token: &str,
    device_hex: &str,
    received_pids: &[impl AsRef<str>],
) -> Vec<u8> {
    let pids: Vec<&[u8]> = received_pids
        .iter()
        .map(|p| p.as_ref().as_bytes())
        .collect();
    login_frame_bytes(user, auth_token, device_hex, &pids)
}

/// [`login_frame`] with each received id as the bytes `pstr` writes: the original's
/// `pstr(10, pid)` also takes a `bytes` id as it is, and a `str` id as its UTF-8.
pub fn login_frame_bytes(
    user: &str,
    auth_token: &str,
    device_hex: &str,
    received_pids: &[impl AsRef<[u8]>],
) -> Vec<u8> {
    let mut body = [
        pstr(1, "gms-22.48.14-000"),
        pstr(2, "mcs.android.com"),
        pstr(3, user),
        pstr(4, user),
        pstr(5, auth_token),
        pstr(6, format!("android-{device_hex}")),
        pstr(8, [pstr(1, "new_vc"), pstr(2, "1")].concat()),
        pstr(8, [pstr(1, "os_ver"), pstr(2, "android-34")].concat()),
    ]
    .concat();
    body.extend(received_pids.iter().flat_map(|pid| pstr(10, pid.as_ref())));
    body.extend(
        [
            pvar(12, 0u64),
            pvar(14, 1u64),
            pvar(16, 2u64),
            pvar(17, 1u64),
        ]
        .concat(),
    );
    encode_frame(TAG_LOGIN, &body)
}

/// `login_body({"android_id": ..., "security_token": ...}, received_pids)`.
pub fn login_body(
    android_id: u64,
    security_token: u64,
    received_pids: &[impl AsRef<str>],
) -> Vec<u8> {
    login_frame(
        &android_id.to_string(),
        &security_token.to_string(),
        &format!("{android_id:x}"),
        received_pids,
    )
}

/// `encode_frame(tag, payload)`: tag byte, varint length, payload.
pub fn encode_frame(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    (payload.len() as u64).put_varint(&mut out);
    out.extend_from_slice(payload);
    out
}

/// Field numbers of the `DataMessageStanza` text fields and their keys.
const DATA_KEYS: [(u32, &str); 7] = [
    (2, "message_id"),
    (3, "from"),
    (4, "to"),
    (5, "category"),
    (6, "token"),
    (9, "persistent_id"),
    (13, "reg_id"),
];

/// A field of `DataMessageStanza` that `parse_data_message` keeps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DataField<'a> {
    /// One of the text fields, under its key (`persistent_id`, ...).
    Text(&'static str, String),
    /// An app data pair (field 7).
    Pair(String, String),
    /// `raw_data` (field 21).
    Raw(&'a [u8]),
}

/// The fields of a `DataMessageStanza` in order.
pub fn data_fields(payload: &[u8]) -> Result<Vec<DataField<'_>>, ProtoError> {
    let mut out = Vec::new();
    for field in pdecode(payload) {
        let field = field?;
        let (2, &FieldValue::Bytes(val)) = (field.wire, &field.value) else {
            continue;
        };
        let number = field.number.to_u32();
        if let Some((_, key)) = DATA_KEYS.iter().find(|(n, _)| Some(*n) == number) {
            out.push(DataField::Text(key, field.value.text()?));
        } else if number == Some(7) {
            let (mut k, mut v) = (String::new(), String::new());
            for inner in pdecode(val) {
                let inner = inner?;
                if inner.is(1) {
                    k = inner.value.text()?;
                } else if inner.is(2) {
                    v = inner.value.text()?;
                }
            }
            out.push(DataField::Pair(k, v));
        } else if number == Some(21) {
            out.push(DataField::Raw(val));
        }
    }
    Ok(out)
}

/// `parse_data_message(payload)`: the app data pairs and the text fields of a push.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DataMessage {
    pub data: IndexMap<String, String>,
    /// The text fields present, by key (`persistent_id`, `from`, ...), in first-seen order.
    pub fields: IndexMap<&'static str, String>,
    pub raw_data: Option<Vec<u8>>,
}

impl DataMessage {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.fields.get(key).map(String::as_str)
    }
}

pub fn parse_data_message(payload: &[u8]) -> Result<DataMessage, ProtoError> {
    let mut out = DataMessage::default();
    for field in data_fields(payload)? {
        match field {
            DataField::Text(key, v) => {
                out.fields.insert(key, v);
            }
            DataField::Pair(k, v) => {
                out.data.insert(k, v);
            }
            DataField::Raw(raw) => out.raw_data = Some(raw.to_vec()),
        }
    }
    Ok(out)
}

/// A field of `IqStanza` that `parse_iq` keeps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IqField<'a> {
    Type(BigUint),
    Id(String),
    From(String),
    PersistentId(String),
    ExtensionId(BigUint),
    ExtensionData(&'a [u8]),
}

impl IqField<'_> {
    pub fn key(&self) -> &'static str {
        match self {
            Self::Type(_) => "type",
            Self::Id(_) => "id",
            Self::From(_) => "from",
            Self::PersistentId(_) => "persistent_id",
            Self::ExtensionId(_) => "extension_id",
            Self::ExtensionData(_) => "extension_data",
        }
    }
}

/// `parse_iq(payload)`: type (2), id (3), from (4), persistent_id (8) and the extension (7), in
/// order.
pub fn parse_iq(payload: &[u8]) -> Result<Vec<IqField<'_>>, ProtoError> {
    let mut out = Vec::new();
    for field in pdecode(payload) {
        let field = field?;
        match (field.number.to_u32(), field.wire, field.value) {
            (Some(2), 0, FieldValue::Int(v)) => out.push(IqField::Type(v)),
            (Some(3), 2, v) => out.push(IqField::Id(v.text()?)),
            (Some(4), 2, v) => out.push(IqField::From(v.text()?)),
            (Some(8), 2, v) => out.push(IqField::PersistentId(v.text()?)),
            (Some(7), 2, FieldValue::Bytes(ext)) => {
                for inner in pdecode(ext) {
                    match inner? {
                        f if f.is(1) && f.wire == 0 => {
                            if let FieldValue::Int(v) = f.value {
                                out.push(IqField::ExtensionId(v));
                            }
                        }
                        f if f.is(2) && f.wire == 2 => {
                            if let FieldValue::Bytes(v) = f.value {
                                out.push(IqField::ExtensionData(v));
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

/// `selective_ack_payload(pids)`: an `IqStanza` SET with the SelectiveAck extension (12).
pub fn selective_ack_payload(pids: &[impl AsRef<str>]) -> Vec<u8> {
    let pids: Vec<&[u8]> = pids.iter().map(|p| p.as_ref().as_bytes()).collect();
    selective_ack_payload_bytes(&pids)
}

/// [`selective_ack_payload`] with each id as the bytes `pstr` writes (a `bytes` id as it is, a
/// `str` id as its UTF-8).
pub fn selective_ack_payload_bytes(pids: &[impl AsRef<[u8]>]) -> Vec<u8> {
    let sel: Vec<u8> = pids.iter().flat_map(|pid| pstr(1, pid.as_ref())).collect();
    let mut iq = [
        pvar(2, 1u64),
        pstr(3, "_"),
        pstr(7, [pvar(1, 12u64), pstr(2, sel)].concat()),
    ]
    .concat();
    if let Some(last) = pids.last() {
        iq.extend(pstr(8, last.as_ref()));
    }
    iq
}

/// `stream_ack_payload(stream_id)`: the RMQ2 acknowledgement (extension 13) of every server
/// frame through `stream_id`.
pub fn stream_ack_payload(stream_id: impl Varint) -> Vec<u8> {
    [
        pvar(2, 1u64),
        pstr(3, ""),
        pstr(7, [pvar(1, 13u64), pstr(2, b"")].concat()),
        pvar(10, stream_id),
    ]
    .concat()
}

pub fn utc_timestamp(secs: f64) -> String {
    let secs = secs.floor() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// `classify_push(message)` for a parsed push: the Kyiv Digital view of it.
/// `repr(bytes)`: `b'...'` with Python's escapes and quote choice.
pub fn bytes_repr(b: &[u8]) -> String {
    let quote = if b.contains(&b'\'') && !b.contains(&b'"') {
        '"'
    } else {
        '\''
    };
    let mut out = format!("b{quote}");
    for &c in b {
        match c {
            b'\\' => out.push_str("\\\\"),
            b'\t' => out.push_str("\\t"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            c if char::from(c) == quote => {
                out.push('\\');
                out.push(quote);
            }
            0x20..=0x7E => out.push(char::from(c)),
            c => out.push_str(&format!("\\x{c:02x}")),
        }
    }
    out.push(quote);
    out
}
