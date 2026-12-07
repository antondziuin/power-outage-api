//! The writer side of `admin.py`'s admin auth (slice L2 of rust/notes/p5-routes-plan.md), for
//! the core mode, where Rust owns `admin_sessions.json` (ADR-013): `SessionStore` as Python
//! loads and saves it ([`SessionFile`]), `AdminAuth.__init__` with its file
//! ([`AdminAuth::open`]), `check_password`, `issue`, a `revoke` that saves, `still_valid`,
//! `public_url` and `login_redirect`. The door's reader ([`AdminAuth::new`]) never writes.

use super::{
    AdminAuth, Clock, Denial, RequestHead, SESSION_TTL, SessionStore, SessionsError, bearer_token,
    compare_digest, digest, digests, entries, lock, login_location, read_text,
};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use indexmap::IndexMap;
use py_value::PyInt;
use starlette_compat::response::Response;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// `secrets.token_bytes(n)`: where `issue` and the sessions file take their random bytes.
pub type Random = Arc<dyn Fn(usize) -> Result<Vec<u8>, String> + Send + Sync>;

/// `secrets.token_bytes`: the OS CSPRNG.
pub fn system_random() -> Random {
    Arc::new(|n| {
        let mut bytes = vec![0u8; n];
        getrandom::fill(&mut bytes).map_err(|e| format!("OSError: {e}"))?;
        Ok(bytes)
    })
}

/// `secrets.token_urlsafe(n)`: URL-safe base64 of `n` random bytes, without padding.
pub fn token_urlsafe(random: &Random, n: usize) -> Result<String, String> {
    Ok(URL_SAFE_NO_PAD.encode(random(n)?))
}

/// `secrets.token_hex(n)`.
pub fn token_hex(random: &Random, n: usize) -> Result<String, String> {
    Ok(random(n)?.iter().map(|b| format!("{b:02x}")).collect())
}

/// A `str` as `json.dumps` (`ensure_ascii=True`) writes it.
fn json_str(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            c => {
                for unit in c.encode_utf16(&mut [0u16; 2]) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out.push('"');
}

/// A `_save` that failed: Python logs it with `log.exception` and goes on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveError {
    pub path: PathBuf,
    /// The `OSError` text.
    pub error: String,
}

impl SaveError {
    /// The ERROR line of `log.exception` (logger `power.admin`), without the traceback.
    pub fn log_message(&self) -> String {
        format!(
            "Не вдалося зберегти стан сесій адмінки у {}",
            self.path.display()
        )
    }
}

/// What opening the sessions file logged.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Opened {
    /// The damaged or unreadable file replaced by a new key (a WARNING).
    pub replaced: Option<SessionsError>,
    /// The saves that failed (an ERROR each).
    pub save_errors: Vec<SaveError>,
}

impl Opened {
    /// The WARNING of a replaced file.
    pub fn warning_message(&self, path: &Path) -> Option<String> {
        self.replaced.as_ref().map(|e| {
            format!(
                "Файл сесій адмінки {} не прочитано ({}): створюю новий ключ",
                path.display(),
                e.message
            )
        })
    }
}

/// `SessionStore` with its file: the signing key and the revoked nonces in Python's order, with
/// their exact expiry, saved as Python saves them.
pub struct SessionFile {
    path: Option<PathBuf>,
    pub key: Vec<u8>,
    pub revoked: IndexMap<String, PyInt>,
    random: Random,
}

/// `expires <= now`, as the reader prunes (`SessionStore::prune`).
fn expired(expires: &PyInt, now: f64) -> bool {
    expires.saturating_i64() as f64 <= now
}

impl SessionFile {
    /// `SessionStore(path, clock)`: a new random key, then `_load`: the file's key and
    /// revocations, pruned (and saved when some expired); a missing file is saved with the new
    /// key, an unreadable or damaged one replaced by it. `Err` for what Python lets through
    /// (`OverflowError`, `RecursionError`: the app fails to start) and a failed random source.
    pub fn open(path: Option<&Path>, now: f64, random: Random) -> Result<(Self, Opened), String> {
        let key = random(32)?;
        let mut file = SessionFile {
            path: path.map(Path::to_path_buf),
            key,
            revoked: IndexMap::new(),
            random,
        };
        let mut opened = Opened::default();
        let Some(path) = path else {
            return Ok((file, opened));
        };
        match read_text(path).and_then(|text| entries(&text)) {
            Ok((key, revoked)) => {
                file.key = key;
                file.revoked = revoked;
                if file.prune(now) {
                    opened.save_errors.extend(file.save().err());
                }
            }
            Err(e) if e.is_fatal() => return Err(e.to_string()),
            Err(e) => {
                if e.class != "FileNotFoundError" {
                    opened.replaced = Some(e);
                }
                opened.save_errors.extend(file.save().err());
            }
        }
        Ok((file, opened))
    }

    /// The reader's view of this store.
    pub fn store(&self) -> SessionStore {
        let revoked = self.revoked.iter();
        SessionStore {
            key: self.key.clone(),
            revoked: revoked
                .map(|(n, e)| (n.clone(), e.saturating_i64()))
                .collect(),
        }
    }

    /// `json.dumps(state, indent=1) + "\n"`.
    pub fn text(&self) -> String {
        let mut out = String::from("{\n \"key\": ");
        json_str(&STANDARD.encode(&self.key), &mut out);
        out.push_str(",\n \"revoked\": ");
        if self.revoked.is_empty() {
            out.push_str("{}");
        } else {
            out.push('{');
            for (at, (nonce, expires)) in self.revoked.iter().enumerate() {
                out.push_str(if at == 0 { "\n  " } else { ",\n  " });
                json_str(nonce, &mut out);
                out.push_str(&format!(": {expires}"));
            }
            out.push_str("\n }");
        }
        out.push_str("\n}\n");
        out
    }

    /// `_save`: the file replaced through a private temporary file next to it (no file: nothing).
    pub fn save(&self) -> Result<(), SaveError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        replace_private_file(path, &self.text(), &self.random).map_err(|error| SaveError {
            path: path.clone(),
            error,
        })
    }

    /// `_prune`: drops the revocations that expired at `now`; whether any did.
    pub fn prune(&mut self, now: f64) -> bool {
        let before = self.revoked.len();
        self.revoked.retain(|_, expires| !expired(expires, now));
        self.revoked.len() != before
    }

    /// `revoke(nonce, expires)`: prune, add, save.
    pub fn revoke(&mut self, nonce: &str, expires: i64, now: f64) -> Result<(), SaveError> {
        self.prune(now);
        self.revoked
            .insert(nonce.to_string(), PyInt::Small(expires));
        self.save()
    }
}

fn os_error(e: std::io::Error) -> String {
    format!("OSError: {e}")
}

/// `folder.mkdir(mode=0o700, parents=True, exist_ok=True)`: only `folder` itself gets 0o700;
/// pathlib makes its missing parents with the default mode (0o777 less the umask).
pub(crate) fn make_private_folder(folder: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    let builder = {
        let mut builder = std::fs::DirBuilder::new();
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
    };
    #[cfg(not(unix))]
    let builder = std::fs::DirBuilder::new();
    let made = match builder.create(folder) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            match folder.parent().filter(|p| !p.as_os_str().is_empty()) {
                Some(parent) if parent != folder => {
                    std::fs::create_dir_all(parent)?;
                    builder.create(folder)
                }
                _ => Err(e),
            }
        }
        made => made,
    };
    match made {
        Err(_) if folder.is_dir() => Ok(()),
        made => made,
    }
}

/// `_replace_private_file`: the folder made ([`make_private_folder`]), the text written to
/// `.<name>.<token_hex(4)>.tmp` (created exclusively, 0o600) and moved over the file; the
/// temporary file is removed in any case. Python writes it in text mode: `\r\n` on Windows.
fn replace_private_file(path: &Path, text: &str, random: &Random) -> Result<(), String> {
    let parent = path.parent().unwrap_or(Path::new(""));
    if !parent.as_os_str().is_empty() {
        make_private_folder(parent).map_err(os_error)?;
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let temporary = path.with_file_name(format!(".{name}.{}.tmp", token_hex(random, 4)?));
    let text = if cfg!(windows) {
        text.replace('\n', "\r\n")
    } else {
        text.to_string()
    };
    let written = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temporary)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)
    })();
    let removed = match std::fs::remove_file(&temporary) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    };
    written.and(removed).map_err(os_error)
}

impl AdminAuth {
    /// The random source of `issue` (tests and harnesses pass a fixed one).
    pub fn with_random(mut self, random: Random) -> Self {
        self.random = random;
        self
    }

    /// `AdminAuth(password, api_token=..., sessions_file=..., clock=...)` as Python makes it:
    /// with a password, a new random key, then the sessions file loaded, pruned, created or
    /// replaced ([`SessionFile::open`]); [`AdminAuth::revoke_and_save`] writes it.
    pub fn open(
        password: Option<&str>,
        api_token: Option<&str>,
        sessions_file: Option<&Path>,
        clock: Clock,
        random: Random,
    ) -> Result<(AdminAuth, Opened), String> {
        let (digest_of_password, _) = digests(password, api_token)?;
        let mut opened = Opened::default();
        let mut file = None;
        if digest_of_password.is_some() {
            let (sessions, report) = SessionFile::open(sessions_file, clock(), random.clone())?;
            opened = report;
            file = Some(sessions);
        }
        let store = file.as_ref().map(SessionFile::store);
        let mut auth = AdminAuth::new(password, api_token, store, clock)?.with_random(random);
        auth.file = file.filter(|_| sessions_file.is_some()).map(Mutex::new);
        Ok((auth, opened))
    }

    /// `check_password(value)`: the password's UTF-8 bytes (`surrogatepass`) against its digest.
    pub fn check_password(&self, value: &[u8]) -> bool {
        self.password
            .is_some_and(|p| compare_digest(&digest(value), &p))
    }

    /// `issue()`: a new session cookie value and its expiry (unix seconds), 30 days from now.
    pub fn issue(&self) -> Result<(String, i64), String> {
        if self.key.is_none() {
            return Err("RuntimeError: Пароль адміністратора не налаштовано".to_string());
        }
        let now = (self.clock)();
        if now.is_nan() {
            return Err("ValueError: cannot convert float NaN to integer".to_string());
        }
        if now.is_infinite() {
            return Err("OverflowError: cannot convert float infinity to integer".to_string());
        }
        let expires = (now.trunc() as i64).saturating_add(SESSION_TTL);
        let payload = format!("{expires}.{}", token_urlsafe(&self.random, 12)?);
        let signature = self.sign(&payload).unwrap_or_default();
        Ok((format!("{payload}.{signature}"), expires))
    }

    /// `revoke(token)` of Python: the session of a valid cookie is revoked and the sessions file
    /// saved; whether it was a valid session, and the save that failed (Python logs it).
    pub fn revoke_and_save(&self, token: Option<&str>) -> (bool, Option<SaveError>) {
        let Some((expires, nonce)) = self.revoke(token) else {
            return (false, None);
        };
        let saved = self.file.as_ref().map_or(Ok(()), |file| {
            lock(file).revoke(&nonce, expires, (self.clock)())
        });
        (true, saved.err())
    }

    /// `still_valid(request)`: the session cookie, else a Bearer value that matches, without
    /// counting failures (long requests such as SSE).
    pub fn still_valid(&self, head: &RequestHead) -> bool {
        if self
            .session(head.cookie(super::COOKIE_NAME).as_deref())
            .is_some()
        {
            return true;
        }
        let authorization = head.header("authorization").unwrap_or_default();
        bearer_token(&authorization).is_some_and(|value| self.match_bearer(&value).is_some())
    }

    /// The revocations of the file this auth writes, in its order (none without a file).
    pub fn file_revocations(&self) -> Vec<(String, PyInt)> {
        self.file.as_ref().map_or_else(Vec::new, |f| {
            let file = lock(f);
            let pairs = file.revoked.iter();
            pairs.map(|(n, e)| (n.clone(), e.clone())).collect()
        })
    }

    /// The file this auth writes, if any.
    pub fn sessions_file(&self) -> Option<PathBuf> {
        self.file.as_ref().and_then(|f| lock(f).path.clone())
    }
}

/// `urlunsplit((scheme, netloc, path, query, fragment))` of CPython 3.13.
fn urlunsplit(scheme: &str, netloc: &str, path: &str, query: &str, fragment: &str) -> String {
    const USES_NETLOC: &str = "ftp http gopher nntp telnet imap wais file mms https shttp snews \
        prospero rtsp rtsps rtspu rsync svn svn+ssh sftp nfs git git+ssh ws wss itms-services";
    let mut url = path.to_string();
    if !netloc.is_empty() {
        if !url.is_empty() && !url.starts_with('/') {
            url.insert(0, '/');
        }
        url = format!("//{netloc}{url}");
    } else if url.starts_with("//")
        || (USES_NETLOC.split(' ').any(|s| s == scheme) && (url.is_empty() || url.starts_with('/')))
    {
        url.insert_str(0, "//");
    }
    if !scheme.is_empty() {
        url = format!("{scheme}:{url}");
    }
    for (mark, part) in [('?', query), ('#', fragment)] {
        if !part.is_empty() {
            url.push(mark);
            url.push_str(part);
        }
    }
    url
}

/// `public_url(url)`: the provider's link without credentials, query or fragment; `urlsplit`'s
/// `ValueError` as `Err("ValueError: ...")`.
pub fn public_url(url: &str) -> Result<String, String> {
    let parts = py_net::urlsplit::urlsplit(url).map_err(|e| e.to_string())?;
    let host = parts
        .netloc
        .rsplit_once('@')
        .map_or(parts.netloc.as_str(), |(_, h)| h);
    Ok(urlunsplit(&parts.scheme, host, &parts.path, "", ""))
}

/// `login_redirect(request)`: 303 to the login form with the requested address.
pub fn login_redirect(head: &RequestHead) -> Response {
    Denial::Redirect(login_location(head)).response()
}
