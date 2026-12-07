//! The Rust API of the proxy admin routes of `proxy.py` (`create_proxy_router`,
//! app/proxy.py:1554-1741): each endpoint over the source service ([`SourceService`]), its proxy
//! pool and the provider request log, after FastAPI has validated the request (rust/app's core
//! mode does that with request-models and fastapi-compat, routes plan slice R2).
//!
//! An endpoint gives the value FastAPI writes (`dict[str, Any]`), an `HTTPException` the route
//! raises ([`Refusal::Http`]), or the exception line of an error the original does not catch
//! ([`Refusal::Unhandled`], main.py's 500).

use std::sync::Arc;

use group_lookup_rs::port::api::LookupHttp;
use indexmap::IndexMap;
use logs_rs::port::api::{ProviderRequestLog, Query, RequestError, classify_error};
use proxy_import_rs::port::api::{ProxyImportError, parse_proxy_list};
use proxy_pool_rs::port::api::{ConfigTimeouts, ImportCandidate};
use proxy_rs::port::api::{BoxFuture, ProxyError};
use py_value::{PyInt, PyValue};
use request_models::proxy::{
    ProxyPoolCandidateRequest, ProxyPoolImportRequest, ProxyUpdateRequest,
};
use service_rs::port::api::{Error, Given, ProxyUpdate, REQUIRED_EDIT, SourceService};

/// `editable_service()` with the proxy required by the environment.
pub const REQUIRED: &str = REQUIRED_EDIT;
/// `update_proxy` without a field to save, or with a field set to `null`.
pub const NOTHING_TO_SAVE: &str = "Вкажіть параметри проксі для збереження";
/// The 404 of `use` and `DELETE /pool`.
pub const NOT_IN_POOL: &str = "Проксі не знайдено в пулі";
/// `import` whose list has neither a candidate nor an invalid line.
pub const EMPTY_LIST: &str = "Список проксі порожній";
/// The 503 of `import` when the pool cannot store the list (`RuntimeError`).
pub const NOT_SAVED: &str = "Не вдалося зберегти список проксі";
/// The UA pool's limit of `get_provider_logs`'s cap.
const POOL_LIMIT: i64 = 1000;
/// `GET /pool`'s `limit`, `import` and the other answers with the pool: `status_dict(limit=50)`.
const POOL_SHOWN: i64 = 50;

/// What an endpoint raises.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// `HTTPException(status, detail)`.
    Http(u16, String),
    /// An exception the route does not catch: `Class: message`.
    Unhandled(String),
}

/// What an endpoint gives back.
pub type Answer = Result<PyValue, Refusal>;

/// `fetch_proxy_list(url)` of `import` (proxy-import-rs's download, a fake in the harness).
pub type Download =
    Arc<dyn Fn(String) -> BoxFuture<'static, Result<String, ProxyImportError>> + Send + Sync>;

fn unhandled(class: &str, message: &str) -> Refusal {
    Refusal::Unhandled(format!("{class}: {message}"))
}

fn service_error(e: Error) -> Refusal {
    unhandled(&e.class, &e.message)
}

fn pool_error(e: ProxyError) -> Refusal {
    unhandled(&e.class, &e.message)
}

/// `except ValueError as exc: raise HTTPException(422, str(exc))`.
fn value_error(e: Error) -> Refusal {
    match e.class.as_str() {
        "ValueError" => Refusal::Http(422, e.message),
        _ => service_error(e),
    }
}

fn dict(items: Vec<(&str, PyValue)>) -> PyValue {
    PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn text(value: &str) -> PyValue {
    PyValue::Str(value.to_string())
}

/// `max(low, min(int(value), high))`.
pub fn bounded(value: &PyInt, low: i64, high: i64) -> i64 {
    value.saturating_i64().clamp(low, high)
}

/// `body.model_dump(exclude_unset=True)` of a `ProxyUpdateRequest` as service-rs's
/// [`ProxyUpdate`]: a field not given is unset, a `null` stays `null`.
pub fn update_of(body: &ProxyUpdateRequest) -> ProxyUpdate {
    fn given<T: Clone>(set: bool, value: &Option<T>) -> Given<T> {
        match (set, value) {
            (false, _) => Given::Unset,
            (true, None) => Given::Null,
            (true, Some(value)) => Given::Value(value.clone()),
        }
    }
    let set = |name: &str| body.fields_set.contains(name);
    ProxyUpdate {
        enabled: given(set("enabled"), &body.enabled),
        host: given(set("host"), &body.host),
        port: given(set("port"), &body.port),
        proxy_type: given(set("proxy_type"), &body.proxy_type),
        username: given(set("username"), &body.username),
        password: given(set("password"), &body.password),
        connect_timeout: given(set("connect_timeout"), &body.connect_timeout),
        read_timeout: given(set("read_timeout"), &body.read_timeout),
        write_timeout: given(set("write_timeout"), &body.write_timeout),
    }
}

/// Whether any field of `update` is `null` (`any(value is None for value in updates.values())`).
fn has_null(update: &ProxyUpdate) -> bool {
    let u = update;
    matches!(u.enabled, Given::Null)
        || matches!(u.host, Given::Null)
        || matches!(u.port, Given::Null)
        || matches!(u.proxy_type, Given::Null)
        || matches!(u.username, Given::Null)
        || matches!(u.password, Given::Null)
        || matches!(u.connect_timeout, Given::Null)
        || matches!(u.read_timeout, Given::Null)
        || matches!(u.write_timeout, Given::Null)
}

/// The fields of `update` without its `null`s (`{k: v for k, v in overrides.items() if v is not
/// None}`).
fn without_nulls(update: ProxyUpdate) -> ProxyUpdate {
    fn keep<T>(given: Given<T>) -> Given<T> {
        match given {
            Given::Null => Given::Unset,
            other => other,
        }
    }
    ProxyUpdate {
        enabled: keep(update.enabled),
        host: keep(update.host),
        port: keep(update.port),
        proxy_type: keep(update.proxy_type),
        username: keep(update.username),
        password: keep(update.password),
        connect_timeout: keep(update.connect_timeout),
        read_timeout: keep(update.read_timeout),
        write_timeout: keep(update.write_timeout),
    }
}

/// `editable_service()`: the 409 while the proxy is the environment's.
pub fn editable<H: LookupHttp + Send + 'static>(svc: &SourceService<H>) -> Result<(), Refusal> {
    match svc.settings().provider_proxy_required {
        true => Err(Refusal::Http(409, REQUIRED.to_string())),
        false => Ok(()),
    }
}

/// `get_proxy()`: `svc.proxy_status()`.
pub fn get_proxy<H: LookupHttp + Send + 'static>(svc: &SourceService<H>) -> Answer {
    svc.proxy_status().map_err(service_error)
}

/// `update_proxy(body)`.
pub async fn update_proxy<H: LookupHttp + Send + 'static>(
    svc: &SourceService<H>,
    body: &ProxyUpdateRequest,
) -> Answer {
    editable(svc)?;
    let updates = update_of(body);
    if updates == ProxyUpdate::default() || has_null(&updates) {
        return Err(Refusal::Http(422, NOTHING_TO_SAVE.to_string()));
    }
    svc.update_proxy(updates).await.map_err(value_error)
}

/// `check_proxy(body)`: the health check of the current proxy, or of the given fields over it.
pub async fn check_proxy<H: LookupHttp + Send + 'static>(
    svc: &SourceService<H>,
    body: Option<&ProxyUpdateRequest>,
) -> Answer {
    let overrides = body.map(|body| without_nulls(update_of(body)));
    let overrides = overrides.filter(|o| *o != ProxyUpdate::default());
    svc.check_proxy(overrides).await.map_err(value_error)
}

/// The query parameters of `GET /logs` (`scope` defaults to `"all"`, `limit` to 200).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogsQuery {
    pub source: Option<String>,
    pub sources: Option<String>,
    pub scope: String,
    pub channel: Option<String>,
    pub status: Option<String>,
    pub operation: Option<String>,
    pub limit: PyInt,
}

/// `[s.strip() for s in (value or "").split(",") if s.strip()]`.
fn listed(value: Option<&str>) -> Vec<String> {
    let parts = value.unwrap_or("").split(',').map(py_text::strip);
    parts
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// `effective_source` of `get_provider_logs`: `sources` when it holds more than spaces, else
/// `source` for `scope == "source"`.
fn effective(q: &LogsQuery) -> Option<String> {
    match q.sources.as_deref() {
        Some(sources) if !py_text::strip(sources).is_empty() => {
            Some(py_text::strip(sources).to_string())
        }
        _ => q
            .source
            .clone()
            .filter(|s| q.scope == "source" && !s.is_empty()),
    }
}

fn opt_text(value: Option<&str>) -> PyValue {
    value.map_or(PyValue::Null, text)
}

fn int(value: i64) -> PyValue {
    PyValue::Int(PyInt::Small(value))
}

/// The summaries of the stored poll runs `get_provider_logs` merges in (`historical`): the last
/// 30 runs of each selected source, each as an entry of the provider log.
fn historical<H: LookupHttp + Send + 'static>(
    svc: &SourceService<H>,
    selected: &[String],
) -> Result<Vec<IndexMap<String, PyValue>>, Refusal> {
    let catalogue = svc.parent.sources();
    let sources = catalogue
        .values()
        .filter(|s| selected.is_empty() || selected.contains(&s.id));
    let mut out = Vec::new();
    for src in sources {
        let Some(db) = svc.parent.databases.get(&src.id) else {
            continue;
        };
        let poller = svc.pollers.get(&src.id);
        let http = src.adapter == "mykolaiv" || src.fetcher.as_deref() == Some("http");
        let http = http || poller.is_some_and(|p| p.fetcher().name() == "http");
        let transport = if http { "http" } else { "browser" };
        let runs = db
            .recent_runs(30)
            .map_err(|e| unhandled(e.class, &e.message))?;
        for run in runs {
            let ok = run.ok != 0;
            let err = run.error.as_deref().filter(|e| !e.is_empty());
            let fallback = ok && err.is_some();
            let error = run.error.clone().map(RequestError::Text);
            let (code, err_text) = classify_error(error.as_ref());
            let snapshot = run
                .snapshot_id
                .map_or("None".to_string(), |id| id.to_string());
            let proxy = err.is_some_and(|e| py_case::lower(e).contains("проксі"));
            let reason = match (fallback, ok) {
                (true, _) => format!(
                    "Знімок #{snapshot} збережено (використано резерв через помилку основного каналу)"
                ),
                (false, true) => format!("Знімок #{snapshot} збережено"),
                (false, false) => "Цикл опитування завершився помилкою".to_string(),
            };
            let timestamp = run.finished_at.clone().filter(|t| !t.is_empty());
            let entry = dict(vec![
                ("id", int(run.id.wrapping_neg())),
                (
                    "timestamp",
                    text(&timestamp.unwrap_or(run.started_at.clone())),
                ),
                ("source_id", text(&src.id)),
                (
                    "operation",
                    text(if fallback {
                        "fallback_schedule"
                    } else {
                        "schedule"
                    }),
                ),
                ("transport", text(if fallback { "http" } else { transport })),
                (
                    "channel",
                    text(match (fallback, proxy) {
                        (true, _) => "fallback",
                        (false, true) => "proxy",
                        (false, false) => "direct",
                    }),
                ),
                ("proxy_protocol", PyValue::Null),
                ("proxy_server", PyValue::Null),
                ("attempt", text("підсумок циклу")),
                (
                    "status",
                    text(match (ok && err.is_none(), fallback) {
                        (true, _) => "ok",
                        (false, true) => "retry",
                        (false, false) => "error",
                    }),
                ),
                ("duration_ms", run.duration_ms.map_or(PyValue::Null, int)),
                ("target", text(&src.url)),
                ("reason", text(&reason)),
                ("error", opt_text(err_text.as_deref())),
                ("error_code", opt_text(code.as_deref())),
            ]);
            if let Ok(entry) = entry.into_dict() {
                out.push(entry);
            }
        }
    }
    Ok(out)
}

/// `get_provider_logs(...)`: the live provider log, with the stored poll runs of the selected
/// sources merged in behind the clear cutoffs.
pub fn get_provider_logs<H: LookupHttp + Send + 'static>(
    svc: &SourceService<H>,
    logs: &ProviderRequestLog,
    q: &LogsQuery,
) -> Answer {
    let effective = effective(q);
    let selected = listed(effective.as_deref());
    let extra = historical(svc, &selected)?;
    let some = |value: &Option<String>| value.clone().filter(|v| !v.is_empty());
    let (channel, status, operation) = (some(&q.channel), some(&q.status), some(&q.operation));
    let query = Query {
        source_id: effective.as_deref(),
        channel: channel.as_deref(),
        status: status.as_deref(),
        operation: operation.as_deref(),
        fallback_entries: Some(&extra),
    };
    let found = logs
        .query(&query)
        .map_err(|e| unhandled(e.class, &e.message))?;
    let found = found.capped(q.limit.saturating_i64());
    let summary = serde_json::to_value(found.summary).unwrap_or_default();
    let summary = py_value::bridge::from_bridge(&summary).unwrap_or(PyValue::Null);
    let count = |n: usize| int(i64::try_from(n).unwrap_or(i64::MAX));
    let shown = found.logs.into_iter().map(PyValue::Dict).collect();
    Ok(dict(vec![
        ("count", count(found.count)),
        ("total_matching", count(found.total_matching)),
        ("summary", summary),
        ("logs", PyValue::List(shown)),
    ]))
}

/// `clear_provider_logs(source, sources, scope)`: the entries removed from the live log.
pub fn clear_provider_logs(
    logs: &ProviderRequestLog,
    source: Option<&str>,
    sources: Option<&str>,
    scope: &str,
) -> Answer {
    let selected = listed(sources);
    let cleared = if selected.is_empty() {
        let effective = source.filter(|s| scope == "source" && !s.is_empty());
        logs.clear(effective, false)
    } else {
        selected.iter().map(|id| logs.clear(Some(id), false)).sum()
    };
    Ok(dict(vec![(
        "cleared",
        int(i64::try_from(cleared).unwrap_or(i64::MAX)),
    )]))
}

/// `pool.status_dict(limit=...)` as the original's dict.
fn pool_status<H: LookupHttp + Send + 'static>(svc: &SourceService<H>, limit: i64) -> Answer {
    let status = svc.proxy_pool.status_dict(limit).map_err(pool_error)?;
    Ok(PyValue::Dict(status.to_py()))
}

/// `get_proxy_pool(limit)`.
pub fn get_proxy_pool<H: LookupHttp + Send + 'static>(
    svc: &SourceService<H>,
    limit: &PyInt,
) -> Answer {
    pool_status(svc, bounded(limit, 1, POOL_LIMIT))
}

/// Whether `import` downloads its one-line text: an `http(s)` URL with a host, without user
/// information and with a path other than `/` or a query (`urlsplit` failing is no download).
pub fn is_download(text: &str) -> bool {
    if text.contains('\n') || text.contains('\r') {
        return false;
    }
    let Ok(url) = py_net::urlsplit::urlsplit(text) else {
        return false;
    };
    let host = url.hostname().is_some_and(|h| !h.is_empty());
    let path = !matches!(url.path.as_str(), "" | "/") || !url.query.is_empty();
    matches!(url.scheme.as_str(), "http" | "https") && host && url.username().is_none() && path
}

fn import_error(e: ProxyImportError) -> Refusal {
    Refusal::Http(422, e.0.to_string())
}

/// `import_proxy_pool(body)`: a list (or the list a public HTTPS URL gives) parsed and stored,
/// checked in the background; the counts with the list's own line errors, and the pool.
pub async fn import_proxy_pool<H: LookupHttp + Send + 'static>(
    svc: &SourceService<H>,
    body: &ProxyPoolImportRequest,
    download: &Download,
) -> Answer {
    editable(svc)?;
    let mut list = py_text::strip(&body.text).to_string();
    if is_download(&list) {
        list = download(list).await.map_err(import_error)?;
    }
    let parsed = parse_proxy_list(&list, &body.protocol).map_err(import_error)?;
    if parsed.candidates.is_empty() && parsed.invalid() == 0 {
        return Err(Refusal::Http(422, EMPTY_LIST.to_string()));
    }
    let candidates = parsed.candidates.iter().map(|c| ImportCandidate {
        host: c.host.clone(),
        port: int(i64::from(c.port)),
        protocol: c.protocol.as_str().to_string(),
        username: c.credentials.as_ref().map(|c| c.username.clone()),
        password: c.credentials.as_ref().map(|c| c.password.clone()),
        line: i64::try_from(c.line).unwrap_or(i64::MAX),
    });
    let mut result = match svc.proxy_pool.import_candidates(candidates.collect()).await {
        Ok(result) => result,
        Err(e) if e.class == "ValueError" => return Err(Refusal::Http(422, e.message)),
        Err(e) if e.class == "RuntimeError" => return Err(Refusal::Http(503, NOT_SAVED.into())),
        Err(e) => return Err(pool_error(e)),
    };
    let add = |result: &mut IndexMap<String, PyValue>, key: &str, n: usize| {
        let before = match result.get(key) {
            Some(PyValue::Int(n)) => n.saturating_i64(),
            _ => 0,
        };
        let n = i64::try_from(n).unwrap_or(i64::MAX);
        result.insert(key.to_string(), int(before.saturating_add(n)));
    };
    add(&mut result, "duplicates", parsed.duplicates);
    add(&mut result, "invalid", parsed.invalid());
    let line = |item: &PyValue| match item {
        PyValue::Dict(d) => match d.get("line") {
            Some(PyValue::Int(n)) => n.saturating_i64(),
            _ => 0,
        },
        _ => 0,
    };
    let own = parsed.errors.iter().map(|e| {
        let n = i64::try_from(e.line).unwrap_or(i64::MAX);
        dict(vec![("line", int(n)), ("error", text(e.error.0))])
    });
    let mut errors: Vec<PyValue> = own.collect();
    if let Some(PyValue::List(stored)) = result.get("errors") {
        errors.extend(stored.iter().cloned());
    }
    errors.sort_by_key(line);
    result.insert("errors".to_string(), PyValue::List(errors));
    let pool = pool_status(svc, POOL_SHOWN)?;
    result.insert("pool".to_string(), pool);
    Ok(PyValue::Dict(result))
}

/// `use_proxy_pool_candidate(body)`: the pool's proxy becomes the service's (an error of
/// `update_proxy` is not caught).
pub async fn use_proxy_pool_candidate<H: LookupHttp + Send + 'static>(
    svc: &SourceService<H>,
    address: &str,
) -> Answer {
    editable(svc)?;
    let cfg = match svc
        .proxy_pool
        .config_for(address, ConfigTimeouts::default())
    {
        Ok(cfg) => cfg,
        Err(e) if e.class == "KeyError" => return Err(Refusal::Http(404, NOT_IN_POOL.into())),
        Err(e) => return Err(pool_error(e)),
    };
    let update = ProxyUpdate {
        enabled: Given::Value(true),
        host: Given::Value(cfg.host),
        port: Given::Value(cfg.port),
        proxy_type: Given::Value(cfg.proxy_type),
        username: Given::Value(cfg.username),
        password: Given::Value(cfg.password),
        ..ProxyUpdate::default()
    };
    svc.update_proxy(update).await.map_err(service_error)
}

/// `scan_proxy_pool(max_candidates)`: one scan of the pool, at most 50 candidates.
pub async fn scan_proxy_pool<H: LookupHttp + Send + 'static>(
    svc: &SourceService<H>,
    max_candidates: &PyInt,
) -> Answer {
    let bounded_max = bounded(max_candidates, 1, 50);
    editable(svc)?;
    let status = svc.proxy_pool.scan_once(bounded_max).await;
    Ok(PyValue::Dict(status.map_err(pool_error)?.to_py()))
}

/// `add_proxy_pool_candidate(body)`: the proxy added by hand and checked at once.
pub async fn add_proxy_pool_candidate<H: LookupHttp + Send + 'static>(
    svc: &SourceService<H>,
    body: &ProxyPoolCandidateRequest,
) -> Answer {
    editable(svc)?;
    let pool = &svc.proxy_pool;
    let (user, password) = (body.username.as_deref(), body.password.as_deref());
    let port = int(body.port);
    let checked = pool.add_and_check(
        &body.host,
        &port,
        Some(&body.protocol),
        "manual",
        user,
        password,
    );
    let checked = match checked.await {
        Ok(checked) => checked,
        Err(e) if e.class == "ValueError" => return Err(Refusal::Http(422, e.message)),
        Err(e) => return Err(pool_error(e)),
    };
    let pool = pool_status(svc, POOL_SHOWN)?;
    Ok(dict(vec![
        ("checked", PyValue::Dict(checked)),
        ("pool", pool),
    ]))
}

/// `remove_proxy_pool_candidate(address)`.
pub async fn remove_proxy_pool_candidate<H: LookupHttp + Send + 'static>(
    svc: &SourceService<H>,
    address: &str,
) -> Answer {
    editable(svc)?;
    if !svc.proxy_pool.remove(address).await.map_err(pool_error)? {
        return Err(Refusal::Http(404, NOT_IN_POOL.into()));
    }
    let pool = pool_status(svc, POOL_SHOWN)?;
    Ok(dict(vec![("removed", text(address)), ("pool", pool)]))
}
