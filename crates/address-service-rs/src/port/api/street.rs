//! Street lookups, their projection, building lists, subscriptions and the detail view.

use super::*;
use address_db_rs::port::api::NewSnapshot;
use address_model_rs::port::api::{At, Query, Regional};
use db_rs::port::api::{ObservedAt, sqlite_error};
use integration_db_rs::port::api::Projection;
use std::borrow::Cow;

const NO_HOUSES: &str = "Постачальник не повернув достовірного переліку будинків";
const UNKNOWN_BUILDING: &str = "Оберіть будинок із переліку постачальника для цієї вулиці";
const HEADS_SQL: &str = "SELECT building FROM address_building_heads
                WHERE source_id=? AND settlement=? AND street=?";
const HEAD_EXISTS_SQL: &str = "SELECT 1 FROM address_building_heads
                WHERE source_id=? AND settlement=? AND street=? AND building=? LIMIT 1";
const STREET_SUBSCRIPTIONS_SQL: &str =
    "SELECT id,building FROM address_subscriptions WHERE source_id=? AND settlement=?
                    AND street=? AND archived=0 ORDER BY id";
const SUBSCRIBED_SQL: &str = "SELECT building FROM address_subscriptions
                WHERE source_id=? AND settlement=? AND street=? AND enabled=1 AND archived=0";
const ATTEMPT_SQL: &str = "SELECT last_attempted_at FROM address_street_checks
                WHERE source_id=? AND settlement=? AND street=?";
const RESPONSE_SQL: &str = "SELECT r.last_checked_at FROM address_street_heads h
                    JOIN address_street_responses r ON r.id=h.response_id
                    WHERE h.source_id=? AND r.source_id=? AND h.settlement=? AND h.street=?";

/// A record with the provider answer a discovery keeps (`"provider_answer"`).
#[derive(Clone, Debug)]
pub struct Rec {
    pub map: Record,
    pub answer: Option<Arc<Answer>>,
}

impl Rec {
    pub fn of(map: Record) -> Rec {
        Rec { map, answer: None }
    }
}

/// The keyword arguments of `_lookup_locked`.
#[derive(Clone, Debug, Default)]
pub struct Lookup {
    pub refresh: bool,
    pub allow_known: bool,
    pub allow_proxy: bool,
    pub trip_breaker: bool,
    pub buildings: Option<Vec<String>>,
    pub discover: bool,
    pub validate_building: Option<String>,
}

impl Lookup {
    pub fn new(refresh: bool) -> Lookup {
        Lookup {
            refresh,
            allow_proxy: true,
            trip_breaker: true,
            ..Lookup::default()
        }
    }
}

/// The keyword arguments of `polling_health` after `data_status`.
pub struct Health<'a> {
    pub last_error: Option<&'a str>,
    pub enabled: bool,
    pub archived: bool,
    pub connection: Option<&'a rusqlite::Connection>,
}

fn s_(text: &str) -> String {
    text.to_string()
}

fn none_subscript() -> Error {
    Error::new("TypeError", "'NoneType' object is not subscriptable")
}

/// `list(value)` of a value holding str items.
pub(crate) fn strings(value: &PyValue) -> Result<Vec<String>, Error> {
    py_ops::iterate(value)?
        .into_iter()
        .map(|item| match item.as_ref() {
            PyValue::Str(text) => Ok(text.clone()),
            other => Ok(other.py_str()),
        })
        .collect()
}

fn str_list(items: impl IntoIterator<Item = impl Into<String>>) -> PyValue {
    PyValue::List(items.into_iter().map(|x| PyValue::Str(x.into())).collect())
}

/// `_building_keys(raw)`.
pub fn building_keys(raw: &PyValue) -> Result<Vec<String>, Error> {
    match raw {
        PyValue::Dict(map)
            if matches!(map.get("result"), Some(PyValue::Bool(true)))
                && matches!(map.get("data"), Some(PyValue::Dict(_))) =>
        {
            match map.get("data") {
                Some(PyValue::Dict(data)) => Ok(data.keys().cloned().collect()),
                _ => Ok(Vec::new()),
            }
        }
        _ => Err(Error::new("AddressUnavailable", NO_HOUSES)),
    }
}

/// `_cached_buildings(record)`.
fn cached_buildings(record: Option<&Rec>) -> Result<Vec<String>, Error> {
    let Some(record) = record else {
        return Ok(Vec::new());
    };
    match building_keys(field(&record.map, "raw")?) {
        Err(e) if e.class == "AddressUnavailable" => Ok(Vec::new()),
        other => other,
    }
}

/// `{key: context[key] for key in keys if key in context}`, added to `retained`.
fn keep_context(retained: &mut Dict, context: &PyValue, keys: &[&str]) -> Result<(), Error> {
    for key in keys {
        let present = match context {
            PyValue::Dict(map) => map.contains_key(*key),
            PyValue::Str(text) => text.contains(key),
            PyValue::List(items) => items
                .iter()
                .any(|i| matches!(i, PyValue::Str(s) if s == key)),
            other => {
                let class = other.type_name();
                let message = format!("argument of type '{class}' is not iterable");
                return Err(Error::new("TypeError", message));
            }
        };
        if present {
            retained.insert(key.to_string(), py_ops::item(context, key)?.clone());
        }
    }
    Ok(())
}

/// `_prefer_context(context, regional)`.
pub fn prefer_context(context: &Dict, regional: Option<&Dict>) -> Result<bool, Error> {
    let context_version = context_version(context)?;
    let regional_version = match regional {
        Some(r) => revision(Some(field(r, "source_update")?))?,
        None => None,
    };
    Ok(context_version.is_some_and(|c| regional_version.is_none_or(|r| c > r)))
}

/// `_compose_context(regional, context, raw)`: the regional data for normalization, the linked
/// snapshot id and whether the graph came from the regional snapshot.
pub fn compose_context(
    regional: Option<&Dict>,
    context: &PyValue,
    raw: &PyValue,
) -> Result<(Dict, PyValue, bool), Error> {
    let mut combined = regional.cloned().unwrap_or_default();
    let PyValue::Dict(context) = context else {
        return Err(Error::new(
            "TypeError",
            format!("'{}' object is not iterable", context.type_name()),
        ));
    };
    for (k, v) in context {
        combined.insert(k.clone(), v.clone());
    }
    let mut linked = match regional {
        Some(r) => field(r, "id")?.clone(),
        None => PyValue::Null,
    };
    let prefer = prefer_context(context, regional)?;
    if let Some(r) = regional.filter(|_| !prefer) {
        combined.insert("preset".into(), field(r, "preset")?.clone());
        combined.insert("fact".into(), field(r, "fact")?.clone());
        if let PyValue::Dict(raw) = raw
            && (raw.contains_key("fact") || raw.contains_key("preset"))
        {
            linked = PyValue::Null;
        }
    } else if prefer {
        linked = PyValue::Null;
        let fact = or_get(context.get("fact"), "update")?;
        let update = match fact.is_some_and(PyValue::truthy) {
            true => fact,
            false => or_get(context.get("preset"), "updateFact")?,
        };
        combined.insert(
            "source_update".into(),
            update.cloned().unwrap_or(PyValue::Null),
        );
    }
    Ok((combined, linked, regional.is_some() && !prefer))
}

/// `_compose_record(regional, record)`.
pub fn compose_record(
    regional: Option<&Dict>,
    record: &Dict,
) -> Result<(Dict, PyValue, bool), Error> {
    let empty = PyValue::Dict(IndexMap::new());
    let context = match record.get("request_data") {
        Some(PyValue::Dict(data)) => data.get("context").unwrap_or(&empty),
        _ => &empty,
    };
    compose_context(regional, context, field(record, "raw")?)
}

/// `_normalization_response(raw, regional)`: the raw answer without its own graphs when the
/// regional snapshot is newer (`None`: unchanged).
pub fn normalization_response(raw: &PyValue, regional: &Dict) -> Result<Option<PyValue>, Error> {
    let PyValue::Dict(map) = raw else {
        return Ok(None);
    };
    let empty = PyValue::Dict(IndexMap::new());
    let pick = |key| map.get(key).filter(|v| v.truthy()).unwrap_or(&empty);
    let (raw_fact, raw_preset) = (pick("fact"), pick("preset"));
    let mut raw_version = match raw_fact {
        PyValue::Dict(fact) => revision(fact.get("update"))?,
        _ => revision(None)?,
    };
    if raw_version.is_none()
        && let PyValue::Dict(preset) = raw_preset
    {
        raw_version = revision(preset.get("updateFact"))?;
    }
    let latest = revision(regional.get("source_update"))?;
    if let (Some(raw_version), Some(latest)) = (raw_version, latest)
        && latest > raw_version
    {
        let kept = map.iter().filter(|(k, _)| *k != "fact" && *k != "preset");
        return Ok(Some(PyValue::Dict(
            kept.map(|(k, v)| (k.clone(), v.clone())).collect(),
        )));
    }
    Ok(None)
}

impl AddressService {
    /// `normalize_building(response, building, regional_snapshot=regional, ...)`.
    pub(crate) fn normalize(
        &self,
        response: &PyValue,
        building: &str,
        regional: &Dict,
        keys: (&str, &str, &str),
    ) -> Result<PyValue, Error> {
        let query = Query {
            regional_snapshot: Regional::Dict(regional),
            source_id: Cow::Owned(s(keys.0)),
            settlement: Cow::Owned(s(keys.1)),
            street: Cow::Owned(s(keys.2)),
            checked_at: At::Value(&PyValue::Null),
        };
        let building = s(building);
        Ok(address_model_rs::port::api::normalize_building(
            response,
            &building,
            &query,
            self.now(),
        )?)
    }

    /// `_compose(source_id, record)`.
    pub(crate) fn compose(
        &self,
        source_id: &str,
        record: &Dict,
    ) -> Result<(Dict, PyValue, bool), Error> {
        let regional = self.regional_snapshot(source_id)?;
        compose_record(regional.as_deref(), record)
    }

    /// `_is_fresh(response)`.
    pub(crate) fn is_fresh(&self, response: Option<&Dict>) -> Result<bool, Error> {
        let Some(response) = response else {
            return Ok(false);
        };
        let us = age_us(self.now(), text_field(response, "last_checked_at")?)?;
        Ok(total_seconds(us) < self.settings().address_cache_ttl)
    }

    /// `_valid_buildings(source_id, record, buildings=...)`: the normalized states and the
    /// houses that are not valid.
    pub(crate) fn valid_buildings(
        &self,
        source_id: &str,
        record: &Dict,
        buildings: Option<&[String]>,
    ) -> Result<(IndexMap<String, PyValue>, Vec<String>), Error> {
        let (regional, _, _) = self.compose(source_id, record)?;
        let raw = field(record, "raw")?;
        let changed = normalization_response(raw, &regional)?;
        let response = changed.as_ref().unwrap_or(raw);
        let keys = match buildings {
            Some(b) => b.to_vec(),
            None => building_keys(raw)?,
        };
        let (settlement, street) = (
            text_field(record, "settlement")?,
            text_field(record, "street")?,
        );
        let (mut states, mut invalid) = (IndexMap::new(), Vec::new());
        for building in keys {
            if py_text::strip(&building).is_empty()
                || building.chars().count() > 512
                || building.chars().any(|c| (c as u32) < 32)
            {
                invalid.push(building);
                continue;
            }
            match self.normalize(
                response,
                &building,
                &regional,
                (source_id, settlement, street),
            ) {
                Ok(state) => {
                    states.insert(building, state);
                }
                Err(e) if e.is("ValueError") || e.is("TypeError") || e.is("KeyError") => {
                    invalid.push(building);
                }
                Err(e) => return Err(e),
            }
        }
        Ok((states, invalid))
    }

    /// `_subscribed_buildings(...)`: the houses of active subscriptions in the
    /// subscriptions-only profile, else `None`.
    pub(crate) fn subscribed_buildings(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
    ) -> Result<Option<BTreeSet<String>>, Error> {
        if !self.settings().address_subscriptions_only {
            return Ok(None);
        }
        let found = self.parent.db.read(|conn| {
            let mut statement = conn.prepare(SUBSCRIBED_SQL).map_err(sqlite_error)?;
            let rows = statement
                .query_map([source_id, settlement, street], |r| r.get::<_, String>(0))
                .map_err(sqlite_error)?;
            rows.collect::<Result<BTreeSet<_>, _>>()
                .map_err(sqlite_error)
        })?;
        Ok(Some(found))
    }

    fn strings_of(&self, sql: &str, params: [&str; 3]) -> Result<Vec<(i64, String)>, Error> {
        Ok(self.parent.db.read(|conn| {
            let mut statement = conn.prepare(sql).map_err(sqlite_error)?;
            let rows = statement
                .query_map(params, |r| {
                    let id = match r.as_ref().column_count() {
                        2 => r.get::<_, i64>(0)?,
                        _ => 0,
                    };
                    let text = r.get::<_, String>(r.as_ref().column_count() - 1)?;
                    Ok((id, text))
                })
                .map_err(sqlite_error)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(sqlite_error)
        })?)
    }

    /// `_seed_building_cache(...)`: adopt validated legacy provenance as house heads.
    pub(crate) fn seed_building_cache(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        record: Option<&Dict>,
    ) -> Result<(), Error> {
        let store = self.store(source_id)?;
        let retained = self.subscribed_buildings(source_id, settlement, street)?;
        let keys = [store.source_id.as_str(), settlement, street];
        let mut heads: HashSet<String> = self
            .strings_of(HEADS_SQL, keys)?
            .into_iter()
            .map(|r| r.1)
            .collect();
        let allowed = |b: &str| retained.as_ref().is_none_or(|r| r.contains(b));
        if let Some(record) = record {
            let attempt = (|| -> Result<(), Error> {
                let candidates: Vec<String> = building_keys(field(record, "raw")?)?
                    .into_iter()
                    .filter(|b| !heads.contains(b) && allowed(b))
                    .collect();
                let missing: Vec<String> = match candidates.is_empty() {
                    true => Vec::new(),
                    false => {
                        let (valid, _) =
                            self.valid_buildings(source_id, record, Some(&candidates))?;
                        valid.into_keys().collect()
                    }
                };
                if !missing.is_empty() {
                    store.seed_building_heads(int_field(record, "id")?, &missing, None)?;
                    heads.extend(missing);
                }
                Ok(())
            })();
            match attempt {
                Err(e) if e.is("AddressUnavailable") => {}
                other => other?,
            }
        }
        for (id, building) in self.strings_of(STREET_SUBSCRIPTIONS_SQL, keys)? {
            if heads.contains(&building) || !allowed(&building) {
                continue;
            }
            let Some(snapshot) = store.latest_address_snapshot(id)? else {
                continue;
            };
            let original = store.street_response(int_field(&snapshot, "street_response_id")?)?;
            let one = [building.clone()];
            let valid = match self.valid_buildings(source_id, &original, Some(&one)) {
                Err(e) if e.is("AddressUnavailable") => continue,
                other => other?.0,
            };
            if valid.contains_key(&building) {
                store.seed_building_heads(int_field(&original, "id")?, &one, None)?;
                heads.insert(building);
            }
        }
        Ok(())
    }

    /// `_bounded(source_id, operation)`: a provider call limited to `poll_timeout`.
    pub(crate) async fn bounded<T>(
        &self,
        source_id: &str,
        operation: impl Future<Output = Result<T, Error>>,
    ) -> Result<T, Error> {
        let timeout = self.settings().poll_timeout;
        let error = Error::new(
            "FetchError",
            format!(
                "Запит до постачальника {source_id} не завершився за {} с",
                fetchers_rs::port::api::format_0f(timeout)
            ),
        );
        fetchers_rs::port::api::deadline(operation, timeout, error).await
    }

    /// `await _lookup_locked(source_id, settlement, street, ...)` (the caller holds the source
    /// lock).
    fn building_head_exists(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        building: &str,
    ) -> Result<bool, Error> {
        let store_source = self.store(source_id)?.source_id.clone();
        Ok(self.parent.db.read(|conn| {
            let mut stmt = conn.prepare(HEAD_EXISTS_SQL).map_err(sqlite_error)?;
            stmt.exists([store_source.as_str(), settlement, street, building])
                .map_err(sqlite_error)
        })?)
    }

    pub async fn lookup_locked(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        lookup: Lookup,
    ) -> Result<Option<Rec>, Error> {
        self.validate(source_id, settlement, street, lookup.allow_known)
            .await?;
        let fetched = self
            .lookup_fetch(source_id, settlement, street, &lookup)
            .await;
        let (client, answer) = match fetched {
            Ok(Fetch::Cached(record)) => return Ok(Some(record)),
            Ok(Fetch::Answer(client, answer)) => (client, answer),
            Err(e) if e.is("FetchError") => {
                if lookup.trip_breaker {
                    self.pause(source_id, &e);
                }
                let (sid, set, st, msg) = (
                    source_id.to_string(),
                    settlement.to_string(),
                    street.to_string(),
                    e.message.clone(),
                );
                self.run_store_work(move |service| {
                    service.record_street_failure(&sid, &set, &st, &msg)
                })
                .await?;
                return Err(e);
            }
            Err(e) => return Err(e),
        };
        if let Some(fresh) = client.take_fresh_catalog() {
            let sid = source_id.to_string();
            self.run_store_work(move |service| service.adopt_catalog(&sid, &fresh))
                .await?;
        }
        let (discover, validate) = match self.settings().address_subscriptions_only {
            true => (lookup.discover, lookup.validate_building.clone()),
            false => (false, None),
        };
        let (sid, set, st) = (
            source_id.to_string(),
            settlement.to_string(),
            street.to_string(),
        );
        let record = self
            .run_store_work(move |service| {
                service.ingest_street_response(
                    &sid,
                    &set,
                    &st,
                    &answer,
                    discover,
                    validate.as_deref(),
                )
            })
            .await?;
        if requested_buildings(record.as_ref().map(|r| &r.map)).is_none() {
            let key = (
                source_id.to_string(),
                settlement.to_string(),
                street.to_string(),
            );
            let now = self.clock();
            self.st().full_street_checks.insert(key, now);
        }
        Ok(record)
    }

    pub(super) fn require_provider_ready(&self, source_id: &str) -> Result<(), Error> {
        if self.paused_for(source_id) > 0.0 {
            return Err(Error::temporary(super::poll::DEFERRED, "provider_backoff"));
        }
        Ok(())
    }

    async fn lookup_fetch(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        lookup: &Lookup,
    ) -> Result<Fetch, Error> {
        let (sid, set, st, project_fresh) = (
            source_id.to_string(),
            settlement.to_string(),
            street.to_string(),
            !lookup.refresh,
        );
        let cached = self
            .run_store_work(move |service| {
                service.lookup_cached_street(&sid, &set, &st, project_fresh)
            })
            .await?;
        let cached = cached.map(Rec::of);
        let has_head = if self.settings().address_subscriptions_only
            && !lookup.discover
            && let Some(building) = lookup.validate_building.clone()
        {
            let (sid, set, st) = (
                source_id.to_string(),
                settlement.to_string(),
                street.to_string(),
            );
            self.run_store_work(move |service| {
                service.building_head_exists(&sid, &set, &st, &building)
            })
            .await?
        } else {
            true
        };
        let partial = self.settings().address_subscriptions_only
            && (lookup.discover || (lookup.validate_building.is_some() && !has_head));
        if !partial
            && !lookup.refresh
            && self.is_fresh(cached.as_ref().map(|c| &c.map))?
            && requested_buildings(cached.as_ref().map(|c| &c.map)).is_none()
            && let Some(mut record) = cached
        {
            record
                .map
                .insert("checked_now".into(), PyValue::Bool(false));
            return Ok(Fetch::Cached(record));
        }
        self.require_provider_ready(source_id)?;
        let next = self
            .st()
            .next_request
            .get(source_id)
            .copied()
            .unwrap_or(0.0);
        let wait = (next - self.clock()).max(0.0);
        if wait != 0.0 {
            (self.env.sleep)(wait).await;
        }
        struct Pace<'a>(&'a AddressService, &'a str);
        impl Drop for Pace<'_> {
            fn drop(&mut self) {
                let at = self.0.clock() + self.0.settings().address_min_delay;
                self.0.st().next_request.insert(self.1.to_string(), at);
            }
        }
        let pace = Pace(self, source_id);
        let client = self.client(source_id)?;
        let options = LookupOptions {
            allow_proxy: lookup.allow_proxy,
            buildings: lookup.buildings.clone().filter(|b| !b.is_empty()),
        };
        let answer = self
            .bounded(source_id, client.lookup(settlement, street, options))
            .await;
        drop(pace);
        if answer.is_ok() {
            self.resume(source_id);
        }
        let sample = match &answer {
            Ok(_) => Some(false),
            Err(e) if e.kind == Some("http_refusal") => Some(true),
            _ => None,
        };
        self.pace_result(source_id, if lookup.trip_breaker { sample } else { None });
        Ok(Fetch::Answer(client, Arc::new(answer?)))
    }

    /// `_lookup_cached_street(...)`.
    fn lookup_cached_street(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        project_fresh: bool,
    ) -> Result<Option<Record>, Error> {
        let cached = self
            .store(source_id)?
            .latest_street_response(settlement, street)?;
        self.seed_building_cache(source_id, settlement, street, cached.as_ref())?;
        if project_fresh
            && self.is_fresh(cached.as_ref())?
            && let Some(record) = &cached
        {
            self.project_street(source_id, settlement, street, record, false, false)?;
        }
        Ok(cached)
    }

    /// `_record_street_failure(...)`.
    pub(crate) fn record_street_failure(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        error: &str,
    ) -> Result<(), Error> {
        self.store(source_id)?
            .record_street_attempt(settlement, street, Some(error), None)?;
        self.integration_store
            .mark_street_stale(source_id, settlement, street)?;
        Ok(())
    }

    /// `_ingest_street_response(...)`: validate an answer, keep it, project it.
    pub(crate) fn ingest_street_response(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        answer: &Arc<Answer>,
        discover: bool,
        validate_building: Option<&str>,
    ) -> Result<Option<Rec>, Error> {
        let store = self.store(source_id)?;
        // `answer.get("context") or {}`: a provider client gives a dict, but the comprehensions
        // below take any value, as `key in context` and `context[key]` do.
        let empty = PyValue::Dict(IndexMap::new());
        let context = Some(&answer.context)
            .filter(|c| c.truthy())
            .unwrap_or(&empty);
        let mut retained = Dict::new();
        keep_context(&mut retained, context, &["messages", "cekText", "flags"])?;
        let regional = self.regional_snapshot(source_id)?;
        let prefer = |regional: Option<&Dict>| match context {
            PyValue::Dict(map) => prefer_context(map, regional),
            other => Err(py_ops::no_attribute(other, "get").into()),
        };
        if regional.is_none() || prefer(regional.as_deref())? {
            keep_context(&mut retained, context, &["preset", "fact"])?;
        }
        let request_data = PyValue::Dict(dict([
            ("fields", answer.request_data.clone()),
            ("context", PyValue::Dict(retained.clone())),
        ]));
        let candidate = dict([
            ("raw", answer.raw.clone()),
            ("request_data", request_data.clone()),
            ("settlement", s(settlement)),
            ("street", s(street)),
        ]);
        let kind = failure_kind(answer);
        let subscribed = self.subscribed_buildings(source_id, settlement, street)?;
        enum Checked {
            Valid(IndexMap<String, PyValue>, Vec<String>),
            UnknownHouse,
        }
        let checked = (|| -> Result<Checked, Error> {
            let mut buildings = None;
            if let Some(subscribed) = subscribed.as_ref().filter(|_| !discover) {
                let mut requested = subscribed.clone();
                if let Some(b) = validate_building.filter(|b| !b.is_empty()) {
                    requested.insert(b.to_string());
                }
                let keys = building_keys(&answer.raw)?;
                let filtered: Vec<String> = keys
                    .iter()
                    .filter(|b| requested.contains(*b))
                    .cloned()
                    .collect();
                if filtered.is_empty()
                    && let Some(b) = validate_building.filter(|b| !b.is_empty())
                    && !keys.is_empty()
                    && !keys.iter().any(|k| k == b)
                {
                    let (valid_any, _) = self.valid_buildings(source_id, &candidate, None)?;
                    if !valid_any.is_empty() {
                        return Ok(Checked::UnknownHouse);
                    }
                }
                buildings = Some(filtered);
            }
            let (valid, invalid) =
                self.valid_buildings(source_id, &candidate, buildings.as_deref())?;
            if valid.is_empty() {
                return Err(Error::temporary(
                    "Постачальник тимчасово не повернув достовірні дані будинків; очікуємо наступну перевірку",
                    kind,
                ));
            }
            Ok(Checked::Valid(valid, invalid))
        })();
        let (valid, invalid) = match checked {
            Ok(Checked::UnknownHouse) => {
                let fetched = match &answer.fetched_at {
                    Some(at) => at.clone(),
                    None => Fetched::Time(self.now()),
                };
                let mut map = candidate;
                map.insert("source_id".into(), s(source_id));
                let checked_at = match &fetched {
                    Fetched::Time(at) => s(&db_rs::port::api::iso(*at)),
                    Fetched::Text(text) => s(text),
                };
                map.insert("last_checked_at".into(), checked_at);
                map.insert("checked_now".into(), PyValue::Bool(true));
                map.insert("discovered_buildings".into(), PyValue::List(Vec::new()));
                return Ok(Some(Rec {
                    map,
                    answer: Some(Arc::clone(answer)),
                }));
            }
            Ok(Checked::Valid(valid, invalid)) => (valid, invalid),
            Err(e) if e.is("AddressUnavailable") => {
                store.record_street_attempt(settlement, street, Some(&e.message), None)?;
                self.integration_store
                    .mark_street_stale(source_id, settlement, street)?;
                return Err(Error::temporary(e.message, kind));
            }
            Err(e) => return Err(e),
        };
        let fetched = match &answer.fetched_at {
            Some(at) => at.clone(),
            None => Fetched::Time(self.now()),
        };
        let observation = Observation {
            answer,
            fetched: &fetched,
            retained: &retained,
        };
        let Some(subscribed) = subscribed else {
            let observed: Vec<String> = valid.keys().cloned().collect();
            let record = self.retain_street_observation(
                source_id,
                settlement,
                street,
                &observation,
                &answer.raw,
                &observed,
                &invalid,
            )?;
            return Ok(Some(Rec::of(record)));
        };
        let keep: Vec<String> = subscribed
            .iter()
            .filter(|b| valid.contains_key(*b))
            .cloned()
            .collect();
        let record = match keep.is_empty() {
            true => None,
            false => {
                let raw = match &answer.raw {
                    PyValue::Dict(map) => map,
                    _ => return Err(none_subscript()),
                };
                let data = py_ops::item(&answer.raw, "data")?;
                let mut picked = Dict::new();
                for building in &keep {
                    picked.insert(building.clone(), py_ops::item(data, building)?.clone());
                }
                let mut raw = raw.clone();
                raw.insert("data".into(), PyValue::Dict(picked));
                let raw = PyValue::Dict(raw);
                Some(self.retain_street_observation(
                    source_id,
                    settlement,
                    street,
                    &observation,
                    &raw,
                    &keep,
                    &invalid,
                )?)
            }
        };
        if !(discover || validate_building.is_some()) {
            return Ok(record.map(Rec::of));
        }
        let mut map = record.unwrap_or_default();
        for (k, v) in candidate {
            map.insert(k, v);
        }
        map.insert("source_id".into(), s(source_id));
        let checked_at = match &fetched {
            Fetched::Time(at) => s(&db_rs::port::api::iso(*at)),
            Fetched::Text(text) => s(text),
        };
        map.insert("last_checked_at".into(), checked_at);
        map.insert("checked_now".into(), PyValue::Bool(true));
        map.insert(
            "discovered_buildings".into(),
            str_list(valid.keys().cloned()),
        );
        Ok(Some(Rec {
            map,
            answer: Some(Arc::clone(answer)),
        }))
    }

    /// `_retain_street_observation(...)`.
    #[expect(clippy::too_many_arguments, reason = "the original's parameters")]
    fn retain_street_observation(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        observation: &Observation<'_>,
        raw: &PyValue,
        observed: &[String],
        invalid: &[String],
    ) -> Result<Record, Error> {
        let store = self.store(source_id)?;
        let at = match observation.fetched {
            Fetched::Time(at) => ObservedAt::Time(*at),
            Fetched::Text(text) => ObservedAt::Text(text),
        };
        let request_data = PyValue::Dict(dict([
            ("fields", observation.answer.request_data.clone()),
            ("context", PyValue::Dict(observation.retained.clone())),
        ]));
        let mut record = store.save_street_response(
            settlement,
            street,
            raw,
            Some(at),
            &request_data,
            Some(observed),
        )?;
        record.insert(
            "observed_buildings".into(),
            str_list(observed.iter().cloned()),
        );
        record.insert("checked_now".into(), PyValue::Bool(true));
        let error = (!invalid.is_empty()).then_some("Частина даних будинків тимчасово відсутня");
        store.record_street_attempt(settlement, street, error, None)?;
        self.project_street(source_id, settlement, street, &record, true, false)?;
        Ok(record)
    }

    /// `_project_street(...)`: project valid observations atomically.
    pub(crate) fn project_street(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        record: &Dict,
        checked: bool,
        regional_recompute: bool,
    ) -> Result<i64, Error> {
        let store = self.store(source_id)?;
        self.seed_building_cache(source_id, settlement, street, Some(record))?;
        loop {
            let mut heads = store.building_responses(settlement, street)?;
            if let Some(retained) = self.subscribed_buildings(source_id, settlement, street)? {
                heads.retain(|building, _| retained.contains(building));
            }
            let (version, regional) = self.versioned_regional(source_id)?;
            let keys = (source_id, settlement, street);
            let projection = Heads {
                record,
                checked,
                heads: &heads,
                version,
                regional: regional.as_deref(),
                regional_recompute,
            };
            match self.project_heads(keys, &projection) {
                Err(e) if e.class == "RegionalVersionChanged" && !self.stopping() => continue,
                other => return other,
            }
        }
    }

    fn project_heads(&self, keys: (&str, &str, &str), p: &Heads<'_>) -> Result<i64, Error> {
        let (source_id, settlement, street) = keys;
        let (mut states, mut invalid, mut stale) = (IndexMap::new(), Vec::new(), Vec::new());
        let mut check_times = IndexMap::new();
        let mut shared = Vec::new();
        let grouped = self.st().regional_group_ids.get(source_id).cloned();
        let max_age = self.settings().integration_state_max_age_seconds;
        for (building, original) in p.heads {
            let attempt = (|| -> Result<(), Error> {
                let (composed, _, regional_graph) = compose_record(p.regional, original)?;
                let raw = field(original, "raw")?;
                let changed = normalization_response(raw, &composed)?;
                let response = changed.as_ref().unwrap_or(raw);
                let state = self.normalize(response, building, &composed, keys)?;
                states.insert(building.clone(), state.clone());
                let same = grouped.as_ref().is_some_and(|g| Some(g.0) == p.version.0);
                if regional_graph
                    && same
                    && py_ops::get(response, "fact")?.is_none_or(|v| matches!(v, PyValue::Null))
                    && py_ops::get(response, "preset")?.is_none_or(|v| matches!(v, PyValue::Null))
                {
                    let lines = py_ops::item(&state, "lines")?;
                    let groups = grouped.as_ref().map(|g| &g.1);
                    let mut all = lines.truthy();
                    for line in py_ops::iterate(lines)? {
                        let group = py_ops::item(&line, "group")?;
                        let known = matches!(group, PyValue::Str(g) if groups.is_some_and(|set| set.contains(g)));
                        all = all && known;
                    }
                    if all {
                        shared.push(building.clone());
                    }
                }
                Ok(())
            })();
            match attempt {
                Err(e) if e.is("ValueError") || e.is("TypeError") || e.is("KeyError") => {
                    invalid.push(building.clone());
                }
                other => other?,
            }
            let at = field(original, "building_checked_at")?;
            let text = match at {
                PyValue::Str(t) => Some(t.clone()),
                _ => None,
            };
            check_times.insert(building.clone(), text.clone());
            let aged = match text {
                None => true,
                Some(t) => match age_us(self.now(), &t) {
                    Ok(us) => total_seconds(us) > max_age,
                    Err(e) if matches!(e.class, "ValueError" | "TypeError") => true,
                    Err(e) => return Err(e),
                },
            };
            if aged {
                stale.push(building.clone());
            }
        }
        let record = p.record;
        let observed: Vec<String> = match (p.checked, record.get("observed_buildings")) {
            (false, _) => Vec::new(),
            (true, Some(value)) if !matches!(value, PyValue::Null) => strings(value)?,
            (true, _) => {
                let mut out = Vec::new();
                for (building, original) in p.heads {
                    if py_ops::py_eq(field(original, "id")?, field(record, "id")?)
                        && py_ops::py_eq(
                            field(original, "building_checked_at")?,
                            field(record, "last_checked_at")?,
                        )
                    {
                        out.push(building.clone());
                    }
                }
                out
            }
        };
        let scope = requested_buildings(Some(record));
        let heads: BTreeSet<String> = p.heads.keys().cloned().collect();
        let mut waiting: BTreeSet<String> = match &scope {
            None => heads.clone(),
            Some(scope) => scope.intersection(&heads).cloned().collect(),
        };
        let seen: Vec<String> = match record.get("observed_buildings") {
            Some(value) => strings(value)?,
            None => heads.iter().cloned().collect(),
        };
        for building in seen {
            waiting.remove(&building);
        }
        let checked_at = match field(record, "last_checked_at")? {
            PyValue::Str(t) => Some(t.as_str()),
            _ => None,
        };
        let projection = Projection {
            invalid_buildings: invalid,
            checked: p.checked,
            checked_buildings: Some(observed),
            checked_at_by_building: Some(check_times),
            stale_buildings: stale,
            waiting_buildings: waiting.into_iter().collect(),
            checked_scope: scope.map(|s| s.into_iter().collect()),
            expected_region: Some(p.version),
            shared_schedule_buildings: shared,
            regional_recompute: p.regional_recompute,
            ..Projection::new(checked_at)
        };
        Ok(self.integration_store.project_street(
            source_id,
            settlement,
            street,
            &states,
            &projection,
        )?)
    }

    /// `_buildings_result(record)`.
    pub(crate) fn buildings_result(&self, record: &Dict) -> Result<Dict, Error> {
        let source_id = text_field(record, "source_id")?;
        let (settlement, street) = (
            text_field(record, "settlement")?,
            text_field(record, "street")?,
        );
        let mut houses = self
            .store(source_id)?
            .cached_building_keys(settlement, street)?;
        if let Some(found) = record.get("discovered_buildings") {
            let mut all: BTreeSet<String> = houses.into_iter().collect();
            all.extend(strings(found)?);
            houses = all.into_iter().collect();
        }
        let candidates = self.reference_buildings(source_id, settlement, street)?;
        let unconfirmed: Vec<String> = candidates
            .iter()
            .filter(|h| !houses.contains(h))
            .cloned()
            .collect();
        if !unconfirmed.is_empty() {
            let mut all: BTreeSet<String> = houses.into_iter().collect();
            all.extend(candidates);
            houses = all.into_iter().collect();
        }
        let raw = field(record, "raw")?;
        let update = py_ops::get(raw, "updateTimestamp")?.cloned();
        let mut out = dict([
            (
                "count",
                int(i64::try_from(houses.len()).unwrap_or(i64::MAX)),
            ),
            ("buildings", str_list(houses)),
            ("fetched_at", field(record, "last_checked_at")?.clone()),
        ]);
        if !unconfirmed.is_empty() {
            out.insert("unconfirmed_buildings".into(), str_list(unconfirmed));
        }
        out.insert("source_update".into(), update.unwrap_or(PyValue::Null));
        out.insert("raw".into(), raw.clone());
        Ok(out)
    }

    /// `_reference_buildings(...)`.
    pub(crate) fn reference_buildings(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
    ) -> Result<Vec<String>, Error> {
        let settings = reference_settings(&self.settings());
        let now = self.now();
        Ok(self.parent.db.snapshot_read(|conn| {
            address_schedule_fallback_rs::port::api::reference_buildings(
                conn, source_id, settlement, street, &settings, now,
            )
        })?)
    }

    fn retained_buildings_result(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
    ) -> Result<Option<Dict>, Error> {
        let store = self.store(source_id)?;
        let houses = store.building_responses(settlement, street)?;
        let Some(first) = houses.values().next() else {
            return Ok(None);
        };
        let cached = store.latest_street_response(settlement, street)?;
        let usable = cached.as_ref().is_some_and(|c| {
            matches!(c.get("raw"), Some(PyValue::Dict(raw)) if matches!(raw.get("result"), Some(PyValue::Bool(true))))
        });
        let cached = match (usable, cached) {
            (true, Some(c)) => c,
            _ => first.clone(),
        };
        let mut out = self.buildings_result(&cached)?;
        out.insert("waiting_for_provider".into(), PyValue::Bool(true));
        Ok(Some(out))
    }

    /// `await buildings(source_id, settlement, street, refresh=...)`.
    pub async fn buildings(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        refresh: bool,
    ) -> Result<Dict, Error> {
        if !refresh && !self.settings().address_subscriptions_only {
            self.validate(source_id, settlement, street, false).await?;
            let store = self.store(source_id)?;
            let (set, st) = (settlement.to_string(), street.to_string());
            let cached = self
                .run_store_work(move |_| Ok(store.latest_street_response(&set, &st)?))
                .await?;
            if self.is_fresh(cached.as_ref())? {
                let lock = self.source_lock(source_id)?;
                if let Ok(_guard) = lock.try_lock() {
                    let (sid, set, st) = (
                        source_id.to_string(),
                        settlement.to_string(),
                        street.to_string(),
                    );
                    self.run_store_work(move |service| {
                        service.project_cached_street(&sid, &set, &st)
                    })
                    .await?;
                }
                let cached = cached.ok_or_else(none_subscript)?;
                return self
                    .run_store_work(move |service| service.buildings_result(&cached))
                    .await;
            }
            let (sid, set, st) = (
                source_id.to_string(),
                settlement.to_string(),
                street.to_string(),
            );
            let candidates = self
                .run_store_work(move |service| service.reference_buildings(&sid, &set, &st))
                .await?;
            if !candidates.is_empty() {
                if let Some(cached) = cached {
                    let mut out = self
                        .run_store_work(move |service| service.buildings_result(&cached))
                        .await?;
                    out.insert("waiting_for_provider".into(), PyValue::Bool(true));
                    return Ok(out);
                }
                let n = int(i64::try_from(candidates.len()).unwrap_or(i64::MAX));
                return Ok(dict([
                    ("count", n),
                    ("buildings", str_list(candidates.clone())),
                    ("unconfirmed_buildings", str_list(candidates)),
                    ("fetched_at", PyValue::Null),
                    ("source_update", PyValue::Null),
                    ("raw", PyValue::Null),
                    ("waiting_for_provider", PyValue::Bool(true)),
                ]));
            }
        }
        let lock = self.source_lock(source_id)?;
        let _guard = lock.lock().await;
        let lookup = Lookup {
            discover: true,
            ..Lookup::new(refresh)
        };
        match self
            .lookup_locked(source_id, settlement, street, lookup)
            .await
        {
            Err(e) if e.class == "TemporaryAddressUnavailable" => {
                let (sid, set, st) = (
                    source_id.to_string(),
                    settlement.to_string(),
                    street.to_string(),
                );
                match self
                    .run_store_work(move |service| {
                        service.retained_buildings_result(&sid, &set, &st)
                    })
                    .await?
                {
                    None => Err(e),
                    Some(retained) => Ok(retained),
                }
            }
            Err(e) => Err(e),
            Ok(record) => {
                self.hand_to_discovery(source_id, settlement, street, record.as_ref())?;
                let record = record.ok_or_else(none_subscript)?;
                self.run_store_work(move |service| service.buildings_result(&record.map))
                    .await
            }
        }
    }

    /// The answer a running discovery of the street asked for (`buildings()` of
    /// fix/live-building-state): handed to it only, the public result keeps its shape.
    fn hand_to_discovery(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        record: Option<&Rec>,
    ) -> Result<(), Error> {
        let key = (s_(source_id), s_(settlement), s_(street));
        let Some(record) = record else {
            return Ok(());
        };
        let map = &record.map;
        let Some(found) = map.get("discovered_buildings") else {
            return Ok(());
        };
        if !self.st().discovering.contains_key(&key) {
            return Ok(());
        }
        let discovered_buildings = strings(found)?;
        let get = |name| map.get(name).cloned().unwrap_or(PyValue::Null);
        let kept = dict([
            ("raw", field(map, "raw")?.clone()),
            ("request_data", get("request_data")),
            ("last_checked_at", get("last_checked_at")),
        ]);
        self.st().discovery_records.insert(
            key,
            DiscoveryRecord {
                map: kept,
                discovered_buildings,
                answer: record.answer.clone(),
            },
        );
        Ok(())
    }

    /// `await street_buildings(source_id, settlement, street)`: every house of a street as the
    /// provider lists it now; one shared request, cached for [`DISCOVERY_TTL_SECONDS`].
    pub async fn street_buildings(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
    ) -> Result<Vec<String>, Error> {
        let key = (
            source_id.to_string(),
            settlement.to_string(),
            street.to_string(),
        );
        let cached = self.st().discovered.get(&key).cloned();
        if let Some((at, houses, _)) = cached
            && self.clock() - at < DISCOVERY_TTL_SECONDS
        {
            return Ok(houses);
        }
        let running = self.st().discovering.get(&key).cloned();
        let task = match running {
            Some(task) => task,
            None => {
                let me = self.me().ok_or_else(Error::cancelled)?;
                let id = self.next_task_id();
                let work_key = key.clone();
                let task = self.spawn_shared(
                    async move {
                        struct Done(Arc<AddressService>, StreetKey, u64);
                        impl Drop for Done {
                            fn drop(&mut self) {
                                let mut st = self.0.st();
                                if st.discovering.get(&self.1).is_some_and(|t| t.id == self.2) {
                                    st.discovering.remove(&self.1);
                                }
                            }
                        }
                        let _done = Done(Arc::clone(&me), work_key.clone(), id);
                        me.discover_street(&work_key).await
                    },
                    |service, mut task| {
                        task.id = id;
                        service.st().discovering.insert(key.clone(), task);
                    },
                );
                Shared { id, ..task }
            }
        };
        task.wait().await
    }

    async fn discover_street(&self, key: &StreetKey) -> Result<Vec<String>, Error> {
        let result = self
            .bounded(&key.0, self.buildings(&key.0, &key.1, &key.2, false))
            .await;
        let record = self.st().discovery_records.remove(key);
        let result = result?;
        if result
            .get("waiting_for_provider")
            .is_some_and(PyValue::truthy)
        {
            return Err(Error::temporary(
                "Постачальник тимчасово не повернув перелік будинків вулиці",
                "invalid_buildings",
            ));
        }
        let unconfirmed: HashSet<String> = match result.get("unconfirmed_buildings") {
            Some(value) if !matches!(value, PyValue::Null) => strings(value)?.into_iter().collect(),
            _ => HashSet::new(),
        };
        let houses: Vec<String> = match &record {
            Some(rec) => {
                let unique: BTreeSet<String> = rec.discovered_buildings.iter().cloned().collect();
                unique.into_iter().collect()
            }
            None => strings(field(&result, "buildings")?)?
                .into_iter()
                .filter(|house| !unconfirmed.contains(house))
                .collect(),
        };
        let now = self.clock();
        let mut st = self.st();
        st.discovered
            .retain(|_, value| now - value.0 < DISCOVERY_TTL_SECONDS);
        while st.discovered.len() >= DISCOVERY_CACHE_STREETS {
            st.discovered.shift_remove_index(0);
        }
        st.discovered
            .insert(key.clone(), (now, houses.clone(), record));
        Ok(houses)
    }

    /// `await discovered_building_state(source_id, settlement, street, building)`: the current
    /// state of one house of a live-discovered street (the picker's shared request, or one it
    /// starts), never persisted; `None` when the provider does not list the house.
    pub async fn discovered_building_state(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        building: &str,
    ) -> Result<Option<Dict>, Error> {
        let houses = self.street_buildings(source_id, settlement, street).await?;
        if !houses.iter().any(|house| house == building) {
            return Ok(None);
        }
        let key = (s_(source_id), s_(settlement), s_(street));
        let record = match self.st().discovered.get(&key) {
            Some((_, cached, record)) if *cached == houses => record.clone(),
            _ => None,
        };
        let Some(record) = record else {
            return Err(Error::temporary(
                "Відповідь постачальника для цієї вулиці вже недоступна; повторіть запит",
                "invalid_buildings",
            ));
        };
        if !record
            .discovered_buildings
            .iter()
            .any(|house| house == building)
        {
            return Ok(None);
        }
        let (sid, set, st, b) = (
            source_id.to_string(),
            settlement.to_string(),
            street.to_string(),
            building.to_string(),
        );
        self.run_store_work(move |service| {
            service.discovered_state((&sid, &set, &st), &b, &record.map)
        })
        .await
        .map(Some)
    }

    /// `await discover_building_for_subscription(source_id, settlement, street, building)`:
    /// validate one live-discovered house before creating a delegated subscription. Reuses the
    /// picker's shared street discovery request (or starts one) without persisting unsubscribed
    /// neighbours; returns `None` when the provider does not confirm the house.
    pub async fn discover_building_for_subscription(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        building: &str,
    ) -> Result<Option<Rec>, Error> {
        let houses = self.street_buildings(source_id, settlement, street).await?;
        if !houses.iter().any(|house| house == building) {
            return Ok(None);
        }
        let key = (s_(source_id), s_(settlement), s_(street));
        let record = match self.st().discovered.get(&key) {
            Some((_, cached, record)) if *cached == houses => record.clone(),
            _ => None,
        };
        let Some(record) = record else {
            return Err(Error::temporary(
                "Відповідь постачальника для цієї вулиці вже недоступна; повторіть запит",
                "invalid_buildings",
            ));
        };
        if !record
            .discovered_buildings
            .iter()
            .any(|house| house == building)
        {
            return Ok(None);
        }
        let (sid, set, st, b) = (
            source_id.to_string(),
            settlement.to_string(),
            street.to_string(),
            building.to_string(),
        );
        let map_check = record.map.clone();
        self.run_store_work(move |service| service.check_house(&sid, (&set, &st, &b), &map_check))
            .await?;
        Ok(Some(Rec {
            map: record.map,
            answer: record.answer,
        }))
    }

    /// `await persist_discovered_subscription(source_id, physical_id, record)`: persist the
    /// initial observation of one newly linked active subscription from a live discovery record,
    /// serialized under the source lock and scoped to that single building so existing
    /// subscribers' fresher observations stay untouched.
    pub async fn persist_discovered_subscription(
        &self,
        source_id: &str,
        physical_id: i64,
        record: &Rec,
    ) -> Result<(), Error> {
        let lock = self.source_lock(source_id)?;
        let _guard = lock.lock().await;
        let sid = source_id.to_string();
        let rec = record.clone();
        self.run_store_work(move |service| {
            service.persist_discovered_subscription_sync(&sid, physical_id, &rec)
        })
        .await
    }

    fn persist_discovered_subscription_sync(
        &self,
        source_id: &str,
        physical_id: i64,
        record: &Rec,
    ) -> Result<(), Error> {
        let Some(answer) = &record.answer else {
            return Ok(());
        };
        let physical = self.store(source_id)?.subscription(physical_id)?;
        if !flag(&physical, "enabled")? || flag(&physical, "archived")? {
            return Ok(());
        }
        let building = text_field(&physical, "building")?;
        let PyValue::Dict(raw_map) = &answer.raw else {
            return Ok(());
        };
        let Some(PyValue::Dict(data_map)) = raw_map.get("data") else {
            return Ok(());
        };
        let Some(house_value) = data_map.get(building) else {
            return Ok(());
        };
        let mut scoped_data = Dict::new();
        scoped_data.insert(building.to_string(), house_value.clone());
        let mut scoped_raw = raw_map.clone();
        scoped_raw.insert("data".into(), PyValue::Dict(scoped_data));
        scoped_raw.insert(
            "requested_buildings".into(),
            str_list([building.to_string()]),
        );
        let scoped_answer = Arc::new(Answer {
            raw: PyValue::Dict(scoped_raw),
            context: answer.context.clone(),
            fetched_at: answer.fetched_at.clone(),
            request_data: answer.request_data.clone(),
            invalid_json: answer.invalid_json,
        });
        let scoped = Rec {
            map: record.map.clone(),
            answer: Some(scoped_answer),
        };
        self.save_new_subscription_state(source_id, &physical, Some(&scoped))
    }

    /// `_discovered_building_state(...)`: composed as a projected house is, saving nothing.
    fn discovered_state(
        &self,
        keys: (&str, &str, &str),
        building: &str,
        record: &Dict,
    ) -> Result<Dict, Error> {
        let (composed, _, _) = self.compose(keys.0, record)?;
        let raw = field(record, "raw")?;
        let changed = normalization_response(raw, &composed)?;
        let response = changed.as_ref().unwrap_or(raw);
        let state = self.normalize(response, building, &composed, keys)?;
        let now = self.now();
        let at = At::Value(&PyValue::Null);
        let state = address_model_rs::port::api::current_schedule_state(&state, &at, now)?;
        let checked = record.get("last_checked_at").cloned();
        let mut result = dict([
            ("state", state.clone()),
            ("last_checked_at", checked.unwrap_or(PyValue::Null)),
        ]);
        let key = [keys.0, keys.1, keys.2, building].map(s_);
        let settings = reference_settings(&self.settings());
        let moment = integration_db_rs::port::api::utc(
            py_datetime::Naive::from_unix_us(now.as_microsecond()).unwrap_or(py_datetime::Naive(0)),
        );
        let reference = self.parent.db.snapshot_read(|conn| {
            address_schedule_fallback_rs::port::api::reference_schedule(
                conn,
                &key,
                Some(&state),
                &settings,
                &moment,
                None,
            )
        })?;
        if let Some(reference) = reference {
            result.insert("schedule_fallback".into(), reference);
        }
        Ok(result)
    }

    /// `_save_subscription_state(source_id, subscription, record, checked=...)`.
    pub(crate) fn save_subscription_state(
        &self,
        source_id: &str,
        subscription: &Dict,
        record: &Dict,
        checked: bool,
    ) -> Result<PyValue, Error> {
        let store = self.store(source_id)?;
        let building = text_field(subscription, "building")?;
        let (settlement, street) = (
            text_field(subscription, "settlement")?,
            text_field(subscription, "street")?,
        );
        let original = store.building_responses(settlement, street)?;
        let Some(original) = original.get(building) else {
            return Err(Error::new(
                "AddressUnavailable",
                "Достовірні дані будинку ще не завантажено",
            ));
        };
        let mut checked = checked && {
            let observed = match record.get("observed_buildings") {
                Some(value) => strings(value)?.iter().any(|b| b == building),
                None => false,
            };
            observed
                || (py_ops::py_eq(field(original, "id")?, field(record, "id")?)
                    && self.is_fresh(Some(original))?)
        };
        if flag(subscription, "last_error")?
            && !record.get("checked_now").is_some_and(PyValue::truthy)
        {
            checked = false;
        }
        let (regional, mut regional_id, regional_graph) = self.compose(source_id, original)?;
        let raw = field(original, "raw")?;
        let changed = normalization_response(raw, &regional)?;
        if matches!(regional_id, PyValue::Null) && regional_graph && changed.is_some() {
            regional_id = regional.get("id").cloned().unwrap_or(PyValue::Null);
        }
        let response = changed.as_ref().unwrap_or(raw);
        let state = self.normalize(
            response,
            building,
            &regional,
            (source_id, settlement, street),
        )?;
        let id = int_field(subscription, "id")?;
        let previous = store.latest_address_snapshot(id)?;
        let old = match &previous {
            Some(p) => field(p, "state")?.clone(),
            None => PyValue::Null,
        };
        let events = address_model_rs::port::api::detect_address_events(&old, &state)?;
        let at = field(original, "building_checked_at")?;
        let fetched_at = match (checked, at) {
            (true, PyValue::Str(t)) => Some(ObservedAt::Text(t)),
            (true, _) => None,
            (false, _) => Some(ObservedAt::Time(self.now())),
        };
        let regional_snapshot_id = match regional_id {
            PyValue::Int(PyInt::Small(i)) => Some(i),
            _ => None,
        };
        let new = NewSnapshot {
            fetched_at,
            regional_snapshot_id,
            events: &events,
            replace_latest: previous.is_some() && events.is_empty(),
            checked,
        };
        let saved = store.save_address_snapshot(id, int_field(original, "id")?, &state, &new)?;
        Ok(saved.to_py())
    }

    /// `_subscription_original(...)`.
    fn subscription_original(
        &self,
        source_id: &str,
        keys: (&str, &str, &str),
        record: Option<&Rec>,
    ) -> Result<Option<Dict>, Error> {
        let (settlement, street, building) = keys;
        if let Some(record) = record
            && let Some(found) = record.map.get("discovered_buildings")
            && strings(found)?.iter().any(|b| b == building)
        {
            return Ok(Some(record.map.clone()));
        }
        let mut heads = self
            .store(source_id)?
            .building_responses(settlement, street)?;
        Ok(heads.shift_remove(building))
    }

    fn save_new_subscription_state(
        &self,
        source_id: &str,
        subscription: &Dict,
        record: Option<&Rec>,
    ) -> Result<(), Error> {
        let record = record.ok_or_else(|| {
            Error::new(
                "TypeError",
                "argument of type 'NoneType' is not a container or iterable",
            )
        })?;
        let mut current = record.map.clone();
        if let Some(answer) = &record.answer {
            let settlement = text_field(subscription, "settlement")?;
            let street = text_field(subscription, "street")?;
            let found =
                self.ingest_street_response(source_id, settlement, street, answer, false, None)?;
            current = found.map(|r| r.map).ok_or_else(none_subscript)?;
        }
        self.save_subscription_state(source_id, subscription, &current, true)?;
        Ok(())
    }

    /// The hint and catalogue check of a subscription to a house without an observation.
    fn hinted(&self, source_id: &str, keys: (&str, &str, &str)) -> Result<bool, Error> {
        let (settlement, street, building) = keys;
        let key = [source_id, settlement, street, building].map(str::to_string);
        let hint = match self.settings().group_lookup_enabled {
            true => {
                let now = self.now();
                self.parent.db.snapshot_read(|conn| {
                    group_lookup_rs::port::api::cached_group(conn, &key, Some(now))
                })?
            }
            false => None,
        };
        let (_, catalog) = self.catalog_snapshot(source_id)?;
        let listed = catalog
            .as_ref()
            .filter(|c| !c.is_empty())
            .and_then(|c| c.get(settlement))
            .is_some_and(|streets| streets.iter().any(|s| s == street));
        Ok(hint.is_some() && listed)
    }

    /// The lookup of `subscribe` and `subscribe_client`: the record and a provider failure.
    async fn subscribe_lookup(
        &self,
        source_id: &str,
        keys: (&str, &str, &str),
    ) -> Result<(Option<Rec>, Option<Error>), Error> {
        let lookup = Lookup {
            validate_building: Some(keys.2.to_string()),
            ..Lookup::new(false)
        };
        match self.lookup_locked(source_id, keys.0, keys.1, lookup).await {
            Ok(record) => Ok((record, None)),
            Err(e) if e.is("AddressUnavailable") || e.is("FetchError") => Ok((None, Some(e))),
            Err(e) => Err(e),
        }
    }

    /// `await subscribe(source_id, settlement, street, building, label)`.
    pub async fn subscribe(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        building: &str,
        label: &str,
    ) -> Result<Dict, Error> {
        let lock = self.source_lock(source_id)?;
        let _guard = lock.lock().await;
        let keys = (settlement, street, building);
        let (record, failure) = self.subscribe_lookup(source_id, keys).await?;
        let (sid, set, st_name, bld, lbl) = (
            source_id.to_string(),
            settlement.to_string(),
            street.to_string(),
            building.to_string(),
            label.to_string(),
        );
        self.run_blocking_store(move |service| {
            service.require_enabled(&sid)?;
            let store = service.store(&sid)?;
            let keys = (set.as_str(), st_name.as_str(), bld.as_str());
            let Some(original) = service.subscription_original(&sid, keys, record.as_ref())? else {
                if service.hinted(&sid, keys)? {
                    let subscription =
                        store.upsert_subscription(&set, &st_name, &bld, &lbl, true)?;
                    return service.detail(&sid, int_field(&subscription, "id")?);
                }
                return Err(
                    failure.unwrap_or_else(|| Error::new("UnknownBuilding", UNKNOWN_BUILDING))
                );
            };
            if let Some(failure) = failure {
                return Err(failure);
            }
            service.check_house(&sid, keys, &original)?;
            let subscription = store.upsert_subscription(&set, &st_name, &bld, &lbl, true)?;
            service.save_new_subscription_state(&sid, &subscription, record.as_ref())?;
            service.detail(&sid, int_field(&subscription, "id")?)
        })
        .await
    }

    /// The normalization that keeps an unknown address from becoming a subscription.
    fn check_house(
        &self,
        source_id: &str,
        keys: (&str, &str, &str),
        original: &Dict,
    ) -> Result<(), Error> {
        let (regional, _, _) = self.compose(source_id, original)?;
        let raw = field(original, "raw")?;
        let changed = normalization_response(raw, &regional)?;
        self.normalize(
            changed.as_ref().unwrap_or(raw),
            keys.2,
            &regional,
            (source_id, keys.0, keys.1),
        )?;
        Ok(())
    }

    /// `await subscribe_client(client_store, user_id, source_id, settlement, street, building,
    /// label)`: validate upstream, then link a private user address.
    #[expect(clippy::too_many_arguments, reason = "the original's parameters")]
    pub async fn subscribe_client(
        &self,
        client_store: &client_db_rs::port::api::ClientStore,
        user_id: i64,
        source_id: &str,
        settlement: &str,
        street: &str,
        building: &str,
        label: &str,
    ) -> Result<Record, Error> {
        let clone_store = || client_db_rs::port::api::ClientStore {
            db: Arc::clone(&client_store.db),
            env: client_store.env.clone(),
            notifications: Arc::clone(&client_store.notifications),
        };
        {
            let cs = clone_store();
            let (sid, set, st_name, bld) = (
                source_id.to_string(),
                settlement.to_string(),
                street.to_string(),
                building.to_string(),
            );
            self.run_blocking_store(move |_| {
                Ok(cs.check_quota(user_id, &sid, &set, &st_name, &bld)?)
            })
            .await?;
        }
        let lock = self.source_lock(source_id)?;
        let _guard = lock.lock().await;
        self.require_enabled(source_id)?;
        let keys = (settlement, street, building);
        let (record, failure) = self.subscribe_lookup(source_id, keys).await?;
        let cs = clone_store();
        let (sid, set, st_name, bld, lbl) = (
            source_id.to_string(),
            settlement.to_string(),
            street.to_string(),
            building.to_string(),
            label.to_string(),
        );
        self.run_blocking_store(move |service| {
            service.require_enabled(&sid)?;
            let keys = (set.as_str(), st_name.as_str(), bld.as_str());
            let Some(original) = service.subscription_original(&sid, keys, record.as_ref())? else {
                if service.hinted(&sid, keys)? {
                    service.require_enabled(&sid)?;
                    return Ok(cs.link_address(user_id, &sid, &set, &st_name, &bld, &lbl)?);
                }
                return Err(
                    failure.unwrap_or_else(|| Error::new("UnknownBuilding", UNKNOWN_BUILDING))
                );
            };
            if let Some(failure) = failure {
                return Err(failure);
            }
            service.check_house(&sid, keys, &original)?;
            let linked = cs.link_address(user_id, &sid, &set, &st_name, &bld, &lbl)?;
            let physical = service
                .store(&sid)?
                .subscription(int_field(&linked, "address_subscription_id")?)?;
            service.save_new_subscription_state(&sid, &physical, record.as_ref())?;
            Ok(linked)
        })
        .await
    }

    /// `detail(source_id, subscription_id)`.
    pub fn detail(&self, source_id: &str, subscription_id: i64) -> Result<Dict, Error> {
        let store = self.store(source_id)?;
        let mut subscription = store.subscription(subscription_id)?;
        let last_checked = field(&subscription, "last_checked_at")?.clone();
        subscription.insert("last_checked".into(), last_checked.clone());
        let last_error = field(&subscription, "last_error")?.clone();
        Self::annotate_deferred(&mut subscription, self.paused_for(source_id) > 0.0);
        let snapshot = match store.latest_address_snapshot(subscription_id)? {
            Some(mut snapshot) => {
                let state = field(&snapshot, "state")?;
                let now = self.now();
                let at = At::Value(&PyValue::Null);
                let current = address_model_rs::port::api::current_schedule_state(state, &at, now)?;
                snapshot.insert("state".into(), current);
                let observed = field(&snapshot, "observed_at")?.clone();
                snapshot.insert("fetched_at".into(), observed);
                snapshot.insert("is_stale".into(), PyValue::Bool(last_error.truthy()));
                Some(snapshot)
            }
            None => None,
        };
        let state = snapshot.as_ref().and_then(|s| s.get("state")).cloned();
        let (settlement, street) = (
            text_field(&subscription, "settlement")?.to_string(),
            text_field(&subscription, "street")?.to_string(),
        );
        let building = text_field(&subscription, "building")?.to_string();
        let mut result = dict([
            ("subscription", PyValue::Dict(subscription.clone())),
            (
                "snapshot",
                snapshot.clone().map_or(PyValue::Null, PyValue::Dict),
            ),
            (
                "poll_status",
                s(self.poll_status(source_id, &subscription)?),
            ),
            (
                "catalog_presence",
                PyValue::Dict(self.catalog_presence(source_id, &settlement, &street)?),
            ),
        ]);
        let has_state = state.as_ref().is_some_and(|s| !matches!(s, PyValue::Null));
        let maximum = PyValue::Float(self.settings().integration_state_max_age_seconds);
        let checked_text = match &last_checked {
            PyValue::Str(t) => Some(t.as_str()),
            _ => None,
        };
        let fresh = address_state_view_rs::port::api::freshness_metadata(
            has_state,
            checked_text,
            last_error.truthy(),
            true,
            &maximum,
            self.now(),
        );
        let status = fresh.data_status;
        let mut data_status = dict([
            ("status", s(status.as_str())),
            ("message", s(status.message())),
        ]);
        let error = match &last_error {
            PyValue::Str(t) => Some(t.as_str()),
            _ => None,
        };
        let health = Health {
            last_error: error,
            enabled: flag(&subscription, "enabled")?,
            archived: flag(&subscription, "archived")?,
            connection: None,
        };
        let polled = self.polling_health(source_id, &settlement, &street, &data_status, &health)?;
        data_status.extend(polled);
        result.insert("data_status".into(), PyValue::Dict(data_status));
        let key = [source_id.to_string(), settlement, street, building];
        let settings = reference_settings(&self.settings());
        let moment = integration_db_rs::port::api::utc(
            py_datetime::Naive::from_unix_us(self.now().as_microsecond())
                .unwrap_or(py_datetime::Naive(0)),
        );
        let state = state.filter(|s| !matches!(s, PyValue::Null));
        let reference = self.parent.db.snapshot_read(|conn| {
            address_schedule_fallback_rs::port::api::reference_schedule(
                conn,
                &key,
                state.as_ref(),
                &settings,
                &moment,
                None,
            )
        })?;
        if let Some(reference) = reference {
            result.insert("schedule_fallback".into(), reference);
        }
        Ok(result)
    }

    /// `polling_health(source_id, settlement, street, data_status=..., ...)`: cache-only
    /// diagnostics of a street's checks.
    pub fn polling_health(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        data_status: &Dict,
        health: &Health<'_>,
    ) -> Result<Dict, Error> {
        let store = self.store(source_id)?;
        let (attempted, checked) = match health.connection {
            None => {
                let attempted = store.street_attempted_at(settlement, street)?;
                let checked = match attempted.as_ref().filter(|a| a.truthy()) {
                    Some(a) => Some(a.clone()),
                    None => store.street_checked_at(settlement, street)?,
                };
                (attempted, checked)
            }
            Some(conn) => {
                let one = |sql: &str, params: &[&str]| -> Result<Option<PyValue>, Error> {
                    let mut statement = conn.prepare(sql).map_err(sqlite_error)?;
                    let mut rows = statement
                        .query(rusqlite::params_from_iter(params.iter()))
                        .map_err(sqlite_error)?;
                    match rows.next().map_err(sqlite_error)? {
                        None => Ok(None),
                        Some(row) => {
                            let cell = row
                                .get::<_, rusqlite::types::Value>(0)
                                .map_err(sqlite_error)?;
                            Ok(Some(catalog::cell_value(cell)))
                        }
                    }
                };
                let attempted = one(ATTEMPT_SQL, &[source_id, settlement, street])?;
                let mut checked = attempted.clone().filter(|a| !matches!(a, PyValue::Null));
                if checked.is_none() {
                    checked = one(RESPONSE_SQL, &[source_id, source_id, settlement, street])?;
                }
                (attempted, checked)
            }
        };
        let (mut reason_code, mut reason) = (None, "");
        let mut retry_after = None;
        if !health.enabled || health.archived || !self.parent.source(source_id)?.enabled {
            reason_code = Some("collection_paused");
            reason = "Відстеження адреси призупинено.";
        } else {
            let paused_for = self.paused_for(source_id);
            let error = py_case::casefold(health.last_error.unwrap_or(""));
            let status = data_status.get("status");
            if paused_for > 0.0 {
                reason_code = Some("provider_backoff");
                reason = "Перевірки джерела відкладено після збою постачальника.";
            } else if health.last_error == Some(super::poll::DEFERRED) {
                reason_code = Some("provider_queue");
                reason = "Адреса в черзі на оновлення.";
            } else if !py_ops::is_str(status, "current") {
                (reason_code, reason) = if error.contains("будинку тимчасово відсутні або неповні")
                {
                    (
                        Some("house_data_unconfirmed"),
                        "Постачальник не підтверджує дані цього будинку.",
                    )
                } else if error.contains("достовірн") && error.contains("будинк") {
                    (
                        Some("street_data_unconfirmed"),
                        "Постачальник не підтверджує перелік будинків вулиці.",
                    )
                } else if health.last_error.is_some_and(|e| !e.is_empty()) {
                    (
                        Some("provider_error"),
                        "Остання перевірка адреси завершилася помилкою постачальника.",
                    )
                } else if py_ops::is_str(status, "pending") {
                    (
                        Some("awaiting_house_observation"),
                        "Очікуємо перше підтверджене спостереження будинку.",
                    )
                } else {
                    (
                        Some("observation_expired"),
                        "Збережені дані потребують повторної перевірки постачальника.",
                    )
                };
            }
            let mut due_in = 0.0;
            match checked.as_ref().filter(|c| c.truthy()) {
                Some(PyValue::Str(text)) => {
                    let text = text.replace('Z', "+00:00");
                    if let Some((local, offset)) = py_datetime::fromisoformat(&text) {
                        let at =
                            i128::from(py_datetime::Naive(local.0 - offset.unwrap_or(0)).unix_us());
                        let age = total_seconds(i128::from(self.now().as_microsecond()) - at);
                        due_in = (self.settings().address_refresh_interval - age).max(0.0);
                    }
                }
                Some(other) => {
                    return Err(py_ops::no_attribute(other, "replace").into());
                }
                None => {}
            }
            let next = self
                .st()
                .next_request
                .get(source_id)
                .copied()
                .unwrap_or(0.0);
            let values = [due_in, paused_for, next - self.clock(), 0.0];
            let mut best = values[0];
            for value in &values[1..] {
                if *value > best {
                    best = *value;
                }
            }
            retry_after = Some(round1(best));
        }
        let retry_not_before = match retry_after {
            Some(seconds) => s(&self.iso_after(seconds)?),
            None => PyValue::Null,
        };
        let mut result = dict([
            ("reason_code", opt_s(reason_code)),
            ("reason", s(reason)),
            ("last_attempt_at", attempted.unwrap_or(PyValue::Null)),
            ("retry_not_before", retry_not_before),
            (
                "retry_after_seconds",
                retry_after.map_or(PyValue::Null, PyValue::Float),
            ),
        ]);
        // A source-wide pause can overlap a failed lookup. Only a street we
        // actually deferred qualifies for the longer notification grace period.
        if health.enabled && !health.archived && health.last_error == Some(super::poll::DEFERRED) {
            result.insert("check_deferred".into(), PyValue::Bool(true));
        }
        Ok(result)
    }

    /// `_poll_status(source_id, subscription)`.
    pub(crate) fn poll_status(
        &self,
        source_id: &str,
        subscription: &Dict,
    ) -> Result<&'static str, Error> {
        let key = (
            source_id.to_string(),
            text_field(subscription, "settlement")?.to_string(),
            text_field(subscription, "street")?.to_string(),
        );
        let st = self.st();
        Ok(if st.active_streets.contains_key(&key) {
            "running"
        } else if st.manual_pending.contains_key(&key) {
            "queued"
        } else {
            "idle"
        })
    }

    /// `_project_cached_street(...)`.
    pub(crate) fn project_cached_street(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
    ) -> Result<(), Error> {
        if let Some(record) = self
            .store(source_id)?
            .latest_street_response(settlement, street)?
        {
            self.project_street(source_id, settlement, street, &record, false, false)?;
        }
        Ok(())
    }
}

/// What `_lookup_locked` got: a fresh cached record or a provider answer.
enum Fetch {
    Cached(Rec),
    Answer(Arc<dyn AddressClient>, Arc<Answer>),
}

impl From<(Arc<dyn AddressClient>, Answer)> for Fetch {
    fn from((client, answer): (Arc<dyn AddressClient>, Answer)) -> Fetch {
        Fetch::Answer(client, Arc::new(answer))
    }
}

/// The parts of an answer `_retain_street_observation` keeps.
struct Observation<'a> {
    answer: &'a Answer,
    fetched: &'a Fetched,
    retained: &'a Dict,
}

/// The arguments of `_project_heads`.
struct Heads<'a> {
    record: &'a Dict,
    checked: bool,
    heads: &'a IndexMap<String, Record>,
    version: catalog::Version,
    regional: Option<&'a Dict>,
    regional_recompute: bool,
}
