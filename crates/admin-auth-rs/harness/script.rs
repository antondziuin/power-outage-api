//! The harness export `script` (`src/port.rs`): the Rust twin of `record-env/admin_twin.py`,
//! which documents the steps. The wall clock moves only on "now" and "tick" steps; the files
//! live in a temporary folder that no output names.

use super::api::{
    self, AdminAuth, Clock, Decision, Failure, GateConfig, Kind, Opened, PasswordRead, Random,
    RequestHead, SessionStore,
};
use serde_json::{Map, Value, json};
use starlette_compat::headers::{RawHeaders, from_latin1, lower_name};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

const INDEX: &str = "IndexError: list index out of range";

fn type_error(message: &str) -> String {
    format!("TypeError: {message}")
}

fn arg(args: &[Value], at: usize) -> Result<&Value, String> {
    args.get(at).ok_or_else(|| INDEX.to_string())
}

fn number(value: &Value) -> Result<f64, String> {
    match value {
        Value::Number(n) => n.as_f64().ok_or_else(|| type_error("not a number")),
        Value::Bool(b) => Ok(f64::from(u8::from(*b))),
        _ => Err(type_error("unsupported operand type")),
    }
}

fn count(value: &Value) -> Result<usize, String> {
    value
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| type_error("an int is required"))
}

fn text(value: &Value) -> Result<&str, String> {
    value
        .as_str()
        .ok_or_else(|| type_error("a str is required"))
}

fn opt_text(value: &Value) -> Result<Option<&str>, String> {
    match value {
        Value::Null => Ok(None),
        other => text(other).map(Some),
    }
}

fn kind(value: &Value) -> Result<Kind, String> {
    match text(value)? {
        "bearer" => Ok(Kind::Bearer),
        "login" => Ok(Kind::Login),
        _ => Err(type_error("the kind is bearer or login")),
    }
}

fn latin1(text: &str) -> Result<Vec<u8>, String> {
    starlette_compat::headers::latin1(text).map_err(|e| format!("UnicodeEncodeError: {e}"))
}

/// A file's content: a str (written as UTF-8) or a list of byte values.
fn file_bytes(value: &Value) -> Result<Vec<u8>, String> {
    match value {
        Value::String(s) => Ok(s.as_bytes().to_vec()),
        Value::Array(items) => items
            .iter()
            .map(|b| b.as_u64().and_then(|b| u8::try_from(b).ok()))
            .collect::<Option<Vec<u8>>>()
            .ok_or_else(|| type_error("file content is a str or a list of byte values")),
        _ => Err(type_error("file content is a str or a list of byte values")),
    }
}

/// The twin's `_spell`: `path` ("<folder>\<name>") written another way (`SPELLINGS`).
fn spell(path: &str, kind: Option<&str>) -> Result<String, String> {
    let Some(kind) = kind else {
        return Ok(path.to_string());
    };
    let (folder, name) = path.rsplit_once('\\').unwrap_or(("", path));
    Ok(match kind {
        "forward" => format!("{folder}/{name}").replace('\\', "/"),
        "mixed" => format!("{folder}/{name}"),
        "dot" => format!("{folder}\\.\\{name}"),
        "double" => format!("{folder}\\\\{name}"),
        "updown" => format!("{folder}\\sub\\..\\{name}"),
        "trailing" => format!("{folder}\\{name}\\"),
        "trailing_dot" => format!("{folder}\\{name}\\."),
        _ => return Err(type_error("unknown spelling")),
    })
}

/// A request of the twin, with the content type the app behind the gate answers with.
fn request(value: &Value) -> Result<(RequestHead, String), String> {
    let Value::Object(fields) = value else {
        return Err(type_error("a request is a dict"));
    };
    let field = |name: &str, default: &str| -> Result<String, String> {
        fields
            .get(name)
            .map_or(Ok(default.to_string()), |v| text(v).map(str::to_string))
    };
    let mut headers = Vec::new();
    for pair in fields
        .get("headers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let [name, value] = pair.as_array().map(Vec::as_slice).unwrap_or_default() else {
            return Err(type_error("a header is [name, value]"));
        };
        headers.push((lower_name(&latin1(text(name)?)?), latin1(text(value)?)?));
    }
    let client = match fields.get("client") {
        None => Some("127.0.0.1".to_string()),
        Some(Value::Null) => None,
        Some(other) => Some(text(other)?.to_string()),
    };
    let head = RequestHead {
        method: field("method", "GET")?,
        path: field("path", "/")?,
        root_path: field("root_path", "")?,
        query: latin1(&field("query", "")?)?,
        scheme: field("scheme", "http")?,
        client,
        headers,
    };
    Ok((head, field("inner_type", "application/json")?))
}

/// A Python int as JSON (a big one as the recorder writes it).
fn int_json(value: &py_value::PyInt) -> Value {
    match value {
        py_value::PyInt::Small(i) => json!(i),
        py_value::PyInt::Big(text) => json!({"$int": text}),
    }
}

fn logs(failure: Option<&Failure>) -> Value {
    let mut out = Vec::new();
    if let Some(failure) = failure {
        out.push(json!(["DEBUG", failure.debug_message()]));
        if let Some(warning) = failure.warning_message() {
            out.push(json!(["WARNING", warning]));
        }
    }
    Value::Array(out)
}

fn fields_json(headers: &RawHeaders) -> Value {
    Value::Array(
        headers
            .fields()
            .iter()
            .map(|(k, v)| json!([from_latin1(k), from_latin1(v)]))
            .collect(),
    )
}

fn sorted(names: &std::collections::HashSet<String>) -> Value {
    let mut names: Vec<&String> = names.iter().collect();
    names.sort();
    json!(names)
}

struct Run {
    now: Arc<Mutex<f64>>,
    /// The calls of the pinned `secrets.token_bytes` so far (the twin's `issued`).
    issued: Arc<AtomicU64>,
    /// The tokens `issue` handed out, for `{"issued": i}`.
    tokens: Vec<String>,
    dir: PathBuf,
    auth: Option<AdminAuth>,
    max_clients: usize,
    config: GateConfig,
}

impl Run {
    fn new() -> Result<Run, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "admin-auth-script-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).map_err(|e| format!("OSError: {e}"))?;
        Ok(Run {
            now: Arc::new(Mutex::new(1_000_000.0)),
            issued: Arc::new(AtomicU64::new(0)),
            tokens: Vec::new(),
            dir,
            auth: None,
            max_clients: api::LOGIN_MAX_CLIENTS,
            config: GateConfig::app(),
        })
    }

    fn clock(&self) -> Clock {
        let now = Arc::clone(&self.now);
        Arc::new(move || *now.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// The twin's pinned `secrets.token_bytes`: (37 k + 11 i) mod 256 for the k-th call.
    fn random(&self) -> Random {
        let issued = Arc::clone(&self.issued);
        Arc::new(move |n| {
            let k = issued.fetch_add(1, Ordering::SeqCst) + 1;
            Ok((0..n as u64)
                .map(|i| ((37 * k + 11 * i) % 256) as u8)
                .collect())
        })
    }

    /// The writer's log lines as the twin writes them: the path as `<sessions>`, also where an
    /// error text shows it inside a repr.
    fn file_logs(&self, opened: &Opened) -> Value {
        let path = self.sessions();
        let shown = path.display().to_string();
        let quoted = py_text::repr(&shown);
        let inner = &quoted[1..quoted.len() - 1];
        let hide = |text: String| {
            text.replace(inner, "<sessions>")
                .replace(&shown, "<sessions>")
        };
        let mut out = Vec::new();
        if let Some(warning) = opened.warning_message(&path) {
            out.push(json!(["WARNING", hide(warning)]));
        }
        for e in &opened.save_errors {
            out.push(json!(["ERROR", hide(e.log_message())]));
        }
        Value::Array(out)
    }

    fn open_step(&mut self, args: &[Value]) -> Result<Value, String> {
        let password = opt_text(arg(args, 0)?)?;
        let token = opt_text(arg(args, 1)?)?;
        let use_file = arg(args, 2)?
            .as_bool()
            .ok_or_else(|| type_error("use_file is a bool"))?;
        self.auth = None;
        let path = self.sessions();
        let file = use_file.then_some(path.as_path());
        let made = AdminAuth::open(password, token, file, self.clock(), self.random());
        let (auth, opened) = match made {
            Ok(made) => made,
            Err(e) => {
                let class = e.split(':').next().unwrap_or_default().to_string();
                return Ok(json!({"error": class, "logs": []}));
            }
        };
        auth.set_max_clients(self.max_clients);
        let revoked = auth.configured().then(|| {
            let pairs = auth.file_revocations().into_iter();
            Value::Array(pairs.map(|(n, e)| json!([n, int_json(&e)])).collect())
        });
        let logs = self.file_logs(&opened);
        let out = json!({"configured": auth.configured(), "revoked": revoked, "logs": logs});
        self.auth = Some(auth);
        Ok(out)
    }

    /// The steps of the sessions writer that need no AdminAuth (the twin's `writer_step`).
    fn writer_step(&mut self, op: &str, args: &[Value]) -> Result<Option<Value>, String> {
        let path = self.sessions();
        Ok(Some(match op {
            "open" => self.open_step(args)?,
            "file" => match std::fs::read(&path) {
                Ok(bytes) if path.is_file() => json!(from_latin1(&bytes)),
                _ => Value::Null,
            },
            "files" => {
                let listing = std::fs::read_dir(&self.dir).map_err(|e| format!("OSError: {e}"))?;
                let mut names: Vec<String> = listing
                    .filter_map(Result::ok)
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect();
                names.sort();
                json!(names)
            }
            "sessions_dir" => {
                let make = arg(args, 0)?.as_bool().unwrap_or(false);
                let _ = if path.is_dir() {
                    std::fs::remove_dir(&path)
                } else {
                    std::fs::remove_file(&path)
                };
                if make {
                    std::fs::create_dir(&path).map_err(|e| format!("OSError: {e}"))?;
                }
                Value::Null
            }
            "resolve" => self.resolve(args)?,
            "login_redirect" => {
                let (head, _) = request(arg(args, 0)?)?;
                let answer = api::login_redirect(&head);
                json!({
                    "status": answer.status,
                    "headers": fields_json(&answer.headers),
                    "body": from_latin1(&answer.body),
                })
            }
            _ => return Ok(None),
        }))
    }

    fn now(&self) -> f64 {
        (self.clock())()
    }

    /// A text with the temporary folder written `<dir>`, also inside a repr and with forward
    /// slashes.
    fn hide_dir(&self, text: &str) -> String {
        let shown = self.dir.display().to_string();
        let quoted = py_text::repr(&shown);
        let inner = &quoted[1..quoted.len() - 1];
        let text = text.replace(inner, "<dir>").replace(&shown, "<dir>");
        text.replace(&shown.replace('\\', "/"), "<dir>")
    }

    /// The password file's path with what `setup` asks for (the twin's `password_setup`).
    fn password_setup(&self, setup: &Value) -> Result<PathBuf, String> {
        let os = |e: std::io::Error| format!("OSError: {e}");
        let flag = |name: &str| setup.get(name).and_then(Value::as_bool) == Some(true);
        let mut path = self.dir.join("admin_password.txt");
        if flag("missing") {
            path = self
                .dir
                .join("new")
                .join("deeper")
                .join("admin_password.txt");
        } else if flag("under_file") {
            std::fs::write(self.dir.join("blocker"), b"x").map_err(os)?;
            path = self.dir.join("blocker").join("admin_password.txt");
        } else if flag("dir") {
            std::fs::create_dir(&path).map_err(os)?;
        } else if let Some(content) = setup.get("readonly") {
            std::fs::write(&path, file_bytes(content)?).map_err(os)?;
            let mut permissions = std::fs::metadata(&path).map_err(os)?.permissions();
            permissions.set_readonly(true);
            std::fs::set_permissions(&path, permissions).map_err(os)?;
        } else if !setup.is_null() {
            std::fs::write(&path, file_bytes(setup)?).map_err(os)?;
        }
        Ok(path)
    }

    /// The twin's `password_cleanup`.
    fn password_cleanup(&self, path: &std::path::Path) {
        if path.is_dir() {
            let _ = std::fs::remove_dir(path);
        } else if let Ok(metadata) = std::fs::metadata(path) {
            let mut permissions = metadata.permissions();
            #[expect(
                clippy::permissions_set_readonly_false,
                reason = "the twin's chmod 0o666"
            )]
            permissions.set_readonly(false);
            let _ = std::fs::set_permissions(path, permissions);
            let _ = std::fs::remove_file(path);
        }
        let _ = std::fs::remove_dir_all(self.dir.join("new"));
        let _ = std::fs::remove_file(self.dir.join("blocker"));
    }

    /// `["resolve", env, setup]`: resolve_password with the pinned random source.
    fn resolve(&self, args: &[Value]) -> Result<Value, String> {
        let env = opt_text(arg(args, 0)?)?.unwrap_or_default();
        let setup = arg(args, 1)?;
        let spelled = setup.get("spelled").and_then(Value::as_str);
        let inner = setup.get("setup").unwrap_or(&Value::Null);
        let path = self.password_setup(if spelled.is_some() { inner } else { setup })?;
        let setting = spell(&path.display().to_string(), spelled)?;
        let resolved = api::resolve_password(env, &setting, &self.random());
        let mut out = Map::new();
        let logs = match resolved {
            Ok(resolved) => {
                out.insert("password".into(), json!(resolved.password));
                resolved.logs
            }
            Err(e) => {
                out.insert("error".into(), json!(self.hide_dir(&e)));
                Vec::new()
            }
        };
        let file = if path.is_dir() {
            json!("<dir>")
        } else {
            match std::fs::read(&path) {
                Ok(bytes) if path.is_file() => json!(from_latin1(&bytes)),
                _ => Value::Null,
            }
        };
        out.insert("file".into(), file);
        let level = |level: i64| {
            if level == api::ERROR {
                "ERROR"
            } else {
                "WARNING"
            }
        };
        let logs = logs.iter().map(|log| {
            let exception = log.exception.as_deref().map(|e| self.hide_dir(e));
            json!([level(log.level), self.hide_dir(&log.message), exception])
        });
        out.insert("logs".into(), Value::Array(logs.collect()));
        self.password_cleanup(&path);
        Ok(Value::Object(out))
    }

    fn set_now(&self, value: f64) {
        *self.now.lock().unwrap_or_else(PoisonError::into_inner) = value;
    }

    fn sessions(&self) -> PathBuf {
        self.dir.join(api::SESSIONS_FILE)
    }

    fn auth_step(&mut self, args: &[Value]) -> Result<Value, String> {
        let password = opt_text(arg(args, 0)?)?;
        let token = opt_text(arg(args, 1)?)?;
        let use_file = arg(args, 2)?
            .as_bool()
            .ok_or_else(|| type_error("use_file is a bool"))?;
        self.auth = None;
        let configured = password.is_some_and(|p| !p.is_empty());
        // AdminAuth checks the token before it touches the sessions file.
        if configured && token == password {
            return Ok(json!({"error": "ValueError"}));
        }
        let (store, key) = if !configured {
            (None, Value::Null)
        } else if !use_file {
            (None, json!("memory"))
        } else {
            match SessionStore::read(&self.sessions(), self.now()) {
                Ok(store) => (Some(store), json!("file")),
                Err(e) if e.is_fatal() => return Ok(json!({"error": e.class})),
                Err(e) if e.class == "FileNotFoundError" => (None, json!("created")),
                Err(e) => (None, json!({"replaced": e.class})),
            }
        };
        let auth = match AdminAuth::new(password, token, store, self.clock()) {
            Ok(auth) => auth.with_random(self.random()),
            Err(e) => return Ok(json!({"error": e.split(':').next().unwrap_or_default()})),
        };
        auth.set_max_clients(self.max_clients);
        let revoked = if configured {
            json!(auth.revoked())
        } else {
            Value::Null
        };
        let out = json!({"configured": auth.configured(), "key": key, "revoked": revoked});
        self.auth = Some(auth);
        Ok(out)
    }

    fn password(&self, args: &[Value]) -> Result<Value, String> {
        let env = opt_text(arg(args, 0)?)?.unwrap_or_default();
        let content = arg(args, 1)?;
        let path = self.dir.join("admin_password.txt");
        let _ = std::fs::remove_file(&path);
        if !content.is_null() {
            std::fs::write(&path, file_bytes(content)?).map_err(|e| format!("OSError: {e}"))?;
        }
        let result = api::read_password(env, &path.to_string_lossy());
        let _ = std::fs::remove_file(&path);
        Ok(match result {
            Err(e) => json!({"error": e.split(':').next().unwrap_or_default()}),
            Ok(PasswordRead::Password(password)) => json!({"password": password}),
            Ok(PasswordRead::Missing) => json!({"generated": true}),
            Ok(PasswordRead::Disabled) => json!({"disabled": true}),
        })
    }

    fn config(&self) -> Value {
        let c = &self.config;
        let mut out = Map::new();
        out.insert("auth_callbacks".into(), sorted(&c.auth_callbacks));
        out.insert("client_prefix".into(), json!(c.client_prefix));
        out.insert("integration_prefix".into(), json!(c.integration_prefixes));
        out.insert("optional".into(), sorted(&c.optional));
        out.insert("pages".into(), sorted(&c.pages));
        out.insert("public".into(), sorted(&c.public));
        out.insert("public_post".into(), sorted(&c.public_post));
        out.insert("public_prefixes".into(), json!(c.public_prefixes));
        Value::Object(out)
    }

    fn gate(&self, value: &Value) -> Result<Value, String> {
        let auth = self
            .auth
            .as_ref()
            .ok_or_else(|| type_error("no auth step before this step"))?;
        let (head, inner_type) = request(value)?;
        let gated = self.config.decide(auth, &head);
        let logs = logs(gated.failure.as_ref());
        let state = match gated.decision {
            Decision::Deny(denial) => {
                let answer = denial.response();
                return Ok(json!({
                    "status": answer.status,
                    "headers": fields_json(&answer.headers),
                    "body": String::from_utf8_lossy(&answer.body),
                    "logs": logs,
                }));
            }
            Decision::Bypass | Decision::Public => json!("unset"),
            Decision::Optional(method) => json!(method.map(|m| m.as_str())),
            Decision::Admitted(method) => json!(method.as_str()),
        };
        let mut headers =
            RawHeaders::from_fields(vec![(b"content-type".to_vec(), latin1(&inner_type)?)]);
        if let Decision::Admitted(_) = gated.decision {
            api::private_headers(&mut headers);
        }
        Ok(
            json!({"status": 200, "headers": fields_json(&headers), "body": "inner", "state": state, "logs": logs}),
        )
    }

    /// Issued token `i` (`{"issued": i}` or the index itself).
    fn issued_token(&self, value: &Value) -> Result<String, String> {
        let at = value.get("issued").unwrap_or(value);
        let at = count(at)?;
        self.tokens
            .get(at)
            .cloned()
            .ok_or_else(|| INDEX.to_string())
    }

    fn with_auth(&mut self, op: &str, args: &[Value]) -> Result<Value, String> {
        let Some(auth) = self.auth.as_ref() else {
            return Ok(json!({"error": "NoAuth"}));
        };
        Ok(match op {
            "reload" => {
                if !auth.configured() {
                    return Err(
                        "AttributeError: 'NoneType' object has no attribute 'revoked'".to_string(),
                    );
                }
                let same = match SessionStore::read(&self.sessions(), self.now()) {
                    Ok(store) => auth.reload(store),
                    Err(e) if e.is_fatal() => return Err(e.to_string()),
                    Err(_) => false,
                };
                json!({"same_key": same, "revoked": auth.revoked()})
            }
            "session" => json!(auth.session(opt_text(arg(args, 0)?)?)),
            "signed" => {
                let payload = format!("{}.{}", text(arg(args, 0)?)?, text(arg(args, 1)?)?);
                match auth.sign(&payload) {
                    None => Value::Null,
                    Some(signature) => json!(auth.session(Some(&format!("{payload}.{signature}")))),
                }
            }
            "match" => json!(auth.match_bearer(text(arg(args, 0)?)?).map(|m| m.as_str())),
            "retry_after" => json!(auth.retry_after(kind(arg(args, 0)?)?, text(arg(args, 1)?)?)),
            "fail" => logs(Some(
                &auth.record_failure(kind(arg(args, 0)?)?, text(arg(args, 1)?)?),
            )),
            "fill" => {
                let (kind, prefix, n) = (
                    kind(arg(args, 0)?)?,
                    text(arg(args, 1)?)?,
                    count(arg(args, 2)?)?,
                );
                for index in 0..n {
                    auth.record_failure(kind, &format!("{prefix}{index}"));
                }
                json!(auth.failure_buckets())
            }
            "keys" => json!(auth.failure_buckets()),
            "reset" => {
                auth.reset_failures(kind(arg(args, 0)?)?, text(arg(args, 1)?)?);
                Value::Null
            }
            "check_password" => json!(auth.check_password(&file_bytes(arg(args, 0)?)?)),
            "issue" => match auth.issue() {
                Err(e) if e.starts_with("RuntimeError:") => json!({"error": "RuntimeError"}),
                Err(e) => return Err(e),
                Ok((token, expires)) => {
                    let (payload, signature) = token.rsplit_once('.').unwrap_or_default();
                    let valid = auth.sign(payload).as_deref() == Some(signature);
                    let out = json!([payload, expires, valid, auth.session(Some(&token))]);
                    self.tokens.push(token);
                    out
                }
            },
            "session_of" => json!(auth.session(Some(&self.issued_token(arg(args, 0)?)?))),
            "logout" => {
                let token = match arg(args, 0)? {
                    Value::Object(_) => Some(self.issued_token(arg(args, 0)?)?),
                    other => opt_text(other)?.map(str::to_string),
                };
                let (revoked, failed) = auth.revoke_and_save(token.as_deref());
                let opened = Opened {
                    replaced: None,
                    save_errors: failed.into_iter().collect(),
                };
                json!([revoked, self.file_logs(&opened)])
            }
            "still_valid" => {
                let mut value = arg(args, 0)?.clone();
                if let Some(at) = value
                    .as_object_mut()
                    .and_then(|r| r.remove("issued_cookie"))
                {
                    let cookie = format!("power_admin={}", self.issued_token(&at)?);
                    if let Some(fields) = value.as_object_mut() {
                        let headers = fields.entry("headers").or_insert_with(|| json!([]));
                        if let Value::Array(list) = headers {
                            list.push(json!(["cookie", cookie]));
                        }
                    }
                }
                json!(auth.still_valid(&request(&value)?.0))
            }
            "identify" => {
                let (head, _) = request(arg(args, 0)?)?;
                let (identity, failure) = auth.identify(&head);
                json!([
                    identity.method.map(|m| m.as_str()),
                    identity.bearer.map(|b| b.as_str()),
                    identity.retry_after,
                    logs(failure.as_ref())
                ])
            }
            other => return Err(format!("ValueError: unknown step '{other}'")),
        })
    }

    fn step(&mut self, step: &Value) -> Result<Value, String> {
        let malformed = || type_error("a step is a list that starts with its name");
        let (op, args) = step
            .as_array()
            .and_then(|s| s.split_first())
            .ok_or_else(malformed)?;
        let op = op.as_str().ok_or_else(malformed)?;
        Ok(match op {
            "now" => {
                self.set_now(number(arg(args, 0)?)?);
                Value::Null
            }
            "tick" => {
                self.set_now(self.now() + number(arg(args, 0)?)?);
                Value::Null
            }
            "max_clients" => {
                self.max_clients = count(arg(args, 0)?)?;
                if let Some(auth) = &self.auth {
                    auth.set_max_clients(self.max_clients);
                }
                Value::Null
            }
            "sessions" => {
                let path = self.sessions();
                match arg(args, 0)? {
                    Value::Null => {
                        let _ = std::fs::remove_file(&path);
                    }
                    content => std::fs::write(&path, file_bytes(content)?)
                        .map_err(|e| format!("OSError: {e}"))?,
                }
                Value::Null
            }
            "password" => self.password(args)?,
            "auth" => self.auth_step(args)?,
            "token_allows" => json!(api::token_allows(
                text(arg(args, 0)?)?,
                text(arg(args, 1)?)?
            )),
            "client_key" => json!(api::client_key(opt_text(arg(args, 0)?)?)),
            "config" => self.config(),
            "bearer_token" | "cross_site" | "navigation" | "https" | "route_path"
            | "login_location" => {
                let (head, _) = request(arg(args, 0)?)?;
                match op {
                    "bearer_token" => json!(api::bearer_token(
                        &head.header("authorization").unwrap_or_default()
                    )),
                    "cross_site" => json!(api::is_cross_site(&head)),
                    "navigation" => json!(api::is_navigation(&head)),
                    "https" => json!(api::is_https(&head)),
                    "route_path" => json!(head.route_path()),
                    _ => json!(api::login_location(&head)),
                }
            }
            "gate" => self.gate(arg(args, 0)?)?,
            _ => match self.writer_step(op, args)? {
                Some(value) => value,
                None => self.with_auth(op, args)?,
            },
        })
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Runs the steps; a failed step gives `{"error": class}`, a malformed one fails the script.
pub fn run(steps: Value) -> Result<Value, String> {
    let Value::Array(steps) = steps else {
        return Err(type_error("steps must be a list"));
    };
    let mut run = Run::new()?;
    let out = steps
        .iter()
        .map(|step| run.step(step))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Value::Array(out))
}
