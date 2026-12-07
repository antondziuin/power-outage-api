//! Catalogue reads, the regional snapshot cache and catalogue collection of the address service.

use super::*;
use db_rs::port::api::{AddressCatalog, SnapshotRow, sqlite_error};
use integration_db_rs::port::api::regional_version;
use rusqlite::types::Value as Cell;
use std::collections::BTreeMap;

/// `regional_version(conn, source_id)`: the newest snapshot id and the catalogue revision.
pub type Version = (Option<i64>, Option<i64>);

/// The provider's street ids of the current catalogue: settlement -> street -> ids.
pub type Refs = BTreeMap<String, BTreeMap<String, Vec<String>>>;

/// A catalogue as settlement -> street names (`{"": streets}` for a flat list).
pub type Streets = IndexMap<String, Vec<String>>;

/// `CatalogMembership`: the exact keys of one catalogue revision (`None`: the saved
/// catalogue of this revision is unusable).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogMembership {
    pub revision: i64,
    pub settlements: Option<HashSet<String>>,
    pub keys: Option<HashSet<(String, String)>>,
}

pub(crate) const SNAPSHOT_SQL: &str =
    "SELECT id,source_id,source_update,preset_json,fact_json,fetched_at,
                messages_json,flags_json,week_day_index FROM snapshots WHERE id=?";
pub(crate) const KNOWN_STREET_SQL: &str = "SELECT
                EXISTS(SELECT 1 FROM address_street_heads
                       WHERE source_id=? AND settlement=? AND street=?) OR
                EXISTS(SELECT 1 FROM address_subscriptions
                       WHERE source_id=? AND settlement=? AND street=? AND archived=0)";

pub(crate) fn cell_value(cell: Cell) -> PyValue {
    match cell {
        Cell::Null => PyValue::Null,
        Cell::Integer(i) => int(i),
        Cell::Real(x) => PyValue::Float(x),
        Cell::Text(t) => PyValue::Str(t),
        Cell::Blob(b) => PyValue::List(b.into_iter().map(|x| int(i64::from(x))).collect()),
    }
}

impl AddressService {
    /// `address_refs(source_id, settlement, street)`: the street's ids on the provider's site.
    pub fn address_refs(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
    ) -> Result<Option<Vec<String>>, Error> {
        let database = self.parent.database(source_id)?;
        let revision = database.latest_catalog_id()?;
        let cached = self.st().refs.get(source_id).cloned();
        let refs = match cached {
            Some((at, refs)) if at == revision => refs,
            _ => {
                let saved = database.current_catalog()?;
                let refs = saved.and_then(|(_, c)| c.address_refs).unwrap_or_default();
                let refs = Arc::new(refs);
                let entry = (revision, Arc::clone(&refs));
                self.st().refs.insert(source_id.to_string(), entry);
                refs
            }
        };
        Ok(refs.get(settlement).and_then(|s| s.get(street)).cloned())
    }

    /// `catalog_snapshot(source_id)`: an atomic revision with its catalogue as settlement ->
    /// streets.
    pub fn catalog_snapshot(
        &self,
        source_id: &str,
    ) -> Result<(Option<i64>, Option<Streets>), Error> {
        let source = self.parent.source(source_id)?;
        if !self.supported(&source.id)? {
            return Ok((None, None));
        }
        let Some((revision, saved)) = self.parent.database(source_id)?.current_catalog()? else {
            return Ok((None, None));
        };
        let streets = match &saved.address_catalog {
            Some(AddressCatalog::Names(names)) => {
                Some(IndexMap::from([(String::new(), names.clone())]))
            }
            Some(AddressCatalog::Settlements(map)) => {
                Some(map.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            }
            None if source.region == "kyiv" => {
                Some(IndexMap::from([(String::new(), saved.streets.clone())]))
            }
            None => None,
        };
        Ok((Some(revision), streets))
    }

    /// `cached_catalog(source_id)`: the persisted successful catalogue.
    pub fn cached_catalog(&self, source_id: &str) -> Result<Option<Streets>, Error> {
        Ok(self.catalog_snapshot(source_id)?.1)
    }

    /// `await catalog(source_id)`: `{}` for an unsupported source.
    pub fn catalog(&self, source_id: &str) -> Result<Streets, Error> {
        if !self.supported(source_id)? {
            return Ok(IndexMap::new());
        }
        self.cached_catalog(source_id)?
            .ok_or_else(|| Error::new("FetchError", CATALOG_NOT_LOADED))
    }

    /// `catalog_membership(source_id)`: the catalogue's exact keys, cached per revision.
    pub fn catalog_membership(
        &self,
        source_id: &str,
    ) -> Result<Option<Arc<CatalogMembership>>, Error> {
        let source = self.parent.source(source_id)?;
        if !self.supported(&source.id)? {
            return Ok(None);
        }
        let revision = self.parent.database(&source.id)?.latest_catalog_id()?;
        let cached = self.st().memberships.get(&source.id).cloned();
        if let Some(cached) = cached
            && Some(cached.revision) == revision
        {
            return Ok(Some(cached));
        }
        let (revision, catalog) = match revision {
            Some(_) => self.catalog_snapshot(&source.id)?,
            None => (None, None),
        };
        let Some(revision) = revision else {
            self.st().memberships.remove(&source.id);
            return Ok(None);
        };
        let membership = match catalog {
            None => CatalogMembership {
                revision,
                settlements: None,
                keys: None,
            },
            Some(catalog) => CatalogMembership {
                revision,
                settlements: Some(catalog.keys().cloned().collect()),
                keys: Some(
                    catalog
                        .iter()
                        .flat_map(|(city, streets)| {
                            streets.iter().map(move |s| (city.clone(), s.clone()))
                        })
                        .collect(),
                ),
            },
        };
        let membership = Arc::new(membership);
        self.st()
            .memberships
            .insert(source.id.clone(), Arc::clone(&membership));
        Ok(Some(membership))
    }

    /// `catalog_presence(source_id, settlement, street)`: present, missing or unknown.
    pub fn catalog_presence(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
    ) -> Result<Dict, Error> {
        let status = |s: &str| dict([("status", PyValue::Str(s.to_string()))]);
        if source_id.is_empty() {
            return Ok(status("unknown"));
        }
        let membership = match self.catalog_membership(source_id) {
            Err(e) if e.class == "KeyError" => return Ok(status("unknown")),
            other => other?,
        };
        let Some(keys) = membership.as_ref().and_then(|m| m.keys.as_ref()) else {
            return Ok(status("unknown"));
        };
        let key = (settlement.to_string(), street.to_string());
        Ok(status(match keys.contains(&key) {
            true => "present",
            false => "missing",
        }))
    }

    /// `_versioned_regional(source_id)`: the regional snapshot's version and its schedules,
    /// messages and flags.
    pub fn versioned_regional(
        &self,
        source_id: &str,
    ) -> Result<(Version, Option<Arc<Dict>>), Error> {
        let database = self.parent.database(source_id)?;
        let read = database.snapshot_read(|conn| {
            let key = regional_version(conn, source_id)?;
            let Some(id) = key.0 else {
                return Ok((key, None, None));
            };
            let cached = self.st().regional_cache.get(source_id).cloned();
            if let Some((at, regional)) = cached
                && at == key
            {
                return Ok((key, Some(regional), None));
            }
            let mut statement = conn.prepare(SNAPSHOT_SQL).map_err(sqlite_error)?;
            let mut rows = statement.query([id]).map_err(sqlite_error)?;
            let row = rows.next().map_err(sqlite_error)?;
            let row = match row {
                None => None,
                Some(r) => {
                    let get = |i: usize| r.get::<_, Cell>(i).map_err(sqlite_error);
                    Some(SnapshotRow {
                        id: r.get(0).map_err(sqlite_error)?,
                        source_id: r.get(1).map_err(sqlite_error)?,
                        source_update: get(2)?,
                        preset_json: get(3)?,
                        fact_json: get(4)?,
                        fetched_at: r.get(5).map_err(sqlite_error)?,
                        messages_json: get(6)?,
                        flags_json: get(7)?,
                        week_day_index: get(8)?,
                        content_hash: Cell::Null,
                        changed: 0,
                        today_ts: None,
                        today_date: None,
                        streets_json: Cell::Null,
                        raw_html: None,
                        catalog_version_id: None,
                    })
                }
            };
            Ok((key, None, row))
        })?;
        let (key, cached, row) = read;
        if let Some(cached) = cached {
            return Ok((key, Some(cached)));
        }
        let Some(row) = row else {
            if key.0.is_none() {
                return Ok((key, None));
            }
            return Err(Error::new(
                "TypeError",
                "'NoneType' object is not subscriptable",
            ));
        };
        let data = database.snapshot_data(&row, false)?;
        let regional = dict([
            ("id", int(row.id)),
            ("source_update", cell_value(row.source_update.clone())),
            ("preset", PyValue::Dict(data.preset.clone())),
            ("fact", data.fact.clone()),
            ("messages", data.messages.clone()),
            ("flags", data.flags.clone()),
        ]);
        let grouped = self.st().regional_group_ids.get(source_id).cloned();
        if grouped.is_none_or(|g| g.0 != row.id) {
            let preset = PyValue::Dict(data.preset);
            let fetched = PyValue::Str(row.fetched_at.clone());
            let groups = grouped_schedules_rs::port::api::snapshot_groups(
                &data.fact,
                &preset,
                &data.flags,
                &fetched,
                self.now(),
            )?;
            let ids = groups
                .map(|g| g.keys().cloned().collect())
                .unwrap_or_default();
            let entry = (row.id, Arc::new(ids));
            self.st()
                .regional_group_ids
                .insert(source_id.to_string(), entry);
        }
        let regional = Arc::new(regional);
        let entry = (key, Arc::clone(&regional));
        self.st()
            .regional_cache
            .insert(source_id.to_string(), entry);
        Ok((key, Some(regional)))
    }

    /// `_regional(source_id)`.
    pub fn regional_snapshot(&self, source_id: &str) -> Result<Option<Arc<Dict>>, Error> {
        Ok(self.versioned_regional(source_id)?.1)
    }

    /// `catalog_collection(source_id)`: the regional collector's state; no network.
    pub fn catalog_collection(&self, source_id: &str) -> Result<Option<Dict>, Error> {
        if !self.regional(source_id)? {
            return Ok(None);
        }
        let id = self.parent.source(source_id)?.id;
        let interval = self.settings().regional_catalog_interval;
        let st = self.st();
        let status = st.catalog_status.get(&id).cloned().unwrap_or_default();
        let running = st.catalog_runs.get(&id).is_some_and(|run| !run.done());
        Ok(Some(dict([
            ("automatic", PyValue::Bool(interval > 0.0)),
            ("interval_seconds", PyValue::Float(interval)),
            ("running", PyValue::Bool(running)),
            (
                "last_attempt_at",
                status
                    .get("last_attempt_at")
                    .cloned()
                    .unwrap_or(PyValue::Null),
            ),
            (
                "last_success_at",
                status
                    .get("last_success_at")
                    .cloned()
                    .unwrap_or(PyValue::Null),
            ),
            (
                "last_error",
                status.get("last_error").cloned().unwrap_or(PyValue::Null),
            ),
        ])))
    }

    /// `_catalog_run(source_id)`: the one collection of a source's catalogue.
    pub(crate) fn catalog_run(&self, source_id: &str) -> Result<Shared<i64>, Error> {
        let id = self.parent.source(source_id)?.id;
        if !self.regional(&id)? {
            return Err(Error::new(
                "ValueError",
                "Довідник цього джерела оновлює регіональний збирач графіків",
            ));
        }
        self.require_enabled(&id)?;
        if self.stopping() {
            return Err(Error::new(
                "AddressPollingDisabled",
                "Сервіс завершує роботу; повторіть пізніше",
            ));
        }
        let running = self.st().catalog_runs.get(&id).cloned();
        if let Some(run) = running
            && !run.done()
        {
            return Ok(run);
        }
        let me = self.me().ok_or_else(Error::cancelled)?;
        let run = self.spawn_shared(async move { me.collect_catalog_now(&id).await }, {
            let id = self.parent.source(source_id)?.id;
            move |service: &AddressService, run: Shared<i64>| {
                service.st().catalog_runs.insert(id, run);
            }
        });
        Ok(run)
    }

    /// `await collect_catalog(source_id)`: collect and publish a regional catalogue; its
    /// revision.
    pub async fn collect_catalog(&self, source_id: &str) -> Result<i64, Error> {
        self.catalog_run(source_id)?.wait().await
    }

    /// `request_catalog(source_id)`: start a collection in the background.
    pub fn request_catalog(&self, source_id: &str) -> Result<(), Error> {
        self.catalog_run(source_id).map(|_| ())
    }

    /// `_collect_catalog(source_id)`.
    async fn collect_catalog_now(&self, source_id: &str) -> Result<i64, Error> {
        struct Attempt<'a>(&'a AddressService, &'a str, bool);
        impl Drop for Attempt<'_> {
            fn drop(&mut self) {
                if !self.2 {
                    let now = db_rs::port::api::iso(self.0.now());
                    let mut st = self.0.st();
                    let status = st.catalog_status.entry(self.1.to_string()).or_default();
                    status.insert("last_attempt_at".into(), s(&now));
                }
            }
        }
        self.st()
            .catalog_status
            .entry(source_id.to_string())
            .or_default();
        let mut attempt = Attempt(self, source_id, false);
        let result = async {
            let catalog = self.client(source_id)?.catalog().await?;
            let database = self.parent.database(source_id)?;
            let catalog_for_save = catalog.clone();
            let revision = self
                .run_store_work(move |_| {
                    let normalized = db_rs::port::api::Catalog::normalize(&catalog_for_save)?;
                    Ok(database.save_catalog(&normalized, None)?)
                })
                .await?;
            Ok::<_, Error>((catalog, revision))
        }
        .await;
        attempt.2 = true;
        let now = db_rs::port::api::iso(self.now());
        let (catalog, revision) = match result {
            Err(e) => {
                let mut st = self.st();
                let status = st.catalog_status.entry(source_id.to_string()).or_default();
                status.insert("last_attempt_at".into(), s(&now));
                if e.class != "CancelledError" {
                    let text: String = e.message.chars().take(300).collect();
                    status.insert("last_error".into(), PyValue::Str(text));
                    drop(st);
                    self.log(
                        log::Level::Warn,
                        &format!("[{source_id}] Довідник адрес не зібрано: {e}"),
                    );
                }
                return Err(e);
            }
            Ok(found) => found,
        };
        {
            let mut st = self.st();
            let status = st.catalog_status.entry(source_id.to_string()).or_default();
            status.insert("last_attempt_at".into(), s(&now));
            status.insert("last_success_at".into(), s(&now));
            status.insert("last_error".into(), PyValue::Null);
            st.catalog_checked
                .insert(source_id.to_string(), self.clock());
        }
        let count = |key: &str| -> Result<usize, Error> {
            Ok(py_ops::iterate(py_ops::item(&catalog, key)?)?.len())
        };
        let (settlements, streets) = (count("address_catalog")?, count("streets")?);
        self.log(
            log::Level::Info,
            &format!(
                "[{source_id}] Довідник адрес оновлено: {settlements} населених пунктів, {streets} вулиць"
            ),
        );
        Ok(revision)
    }

    /// `_adopt_catalog(source_id, catalog)`: tables reread during a street request.
    pub(crate) fn adopt_catalog(&self, source_id: &str, catalog: &PyValue) -> Result<(), Error> {
        let database = self.parent.database(source_id)?;
        let saved = db_rs::port::api::Catalog::normalize(catalog)
            .and_then(|normalized| database.save_catalog(&normalized, None));
        match saved {
            Err(e) if matches!(e.class, "ValueError" | "TypeError") => {
                self.log(
                    log::Level::Warn,
                    &format!(
                        "[{source_id}] Оновлений довідник таблиць постачальника не збережено: {}",
                        e.message
                    ),
                );
                Ok(())
            }
            other => other.map(|_| ()).map_err(Error::from),
        }
    }

    /// `_catalog_due_in(source_id)`: seconds until the next collection.
    pub(crate) fn catalog_due_in(&self, source_id: &str) -> Result<f64, Error> {
        let interval = self.settings().regional_catalog_interval;
        let checked = self.st().catalog_checked.get(source_id).copied();
        if let Some(checked) = checked {
            return Ok((checked + interval - self.clock()).max(0.0));
        }
        let usable = self.catalog_membership(source_id)?.is_some()
            && self
                .catalog_membership(source_id)?
                .is_some_and(|m| m.keys.is_some());
        if !usable {
            return Ok(0.0);
        }
        let observed = self.parent.database(source_id)?.catalog_observed_at()?;
        let Some(observed) = observed else {
            return Ok(0.0);
        };
        match age_us(self.now(), &observed) {
            Ok(us) => Ok((interval - total_seconds(us)).max(0.0)),
            Err(e) if matches!(e.class, "TypeError" | "ValueError") => Ok(0.0),
            Err(e) => Err(e),
        }
    }

    /// `_known_street(...)`: a saved street head or an active subscription.
    pub(crate) fn known_street(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
    ) -> Result<bool, Error> {
        let params = [source_id, settlement, street, source_id, settlement, street];
        Ok(self.parent.db.read(|conn| {
            conn.query_row(KNOWN_STREET_SQL, params, |r| r.get::<_, Cell>(0))
                .map(|cell| cell_value(cell).truthy())
                .map_err(sqlite_error)
        })?)
    }

    /// `_validate_cached_membership(...)`.
    pub(crate) async fn validate(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        allow_known: bool,
    ) -> Result<(), Error> {
        let (source_id, settlement, street) = (
            source_id.to_string(),
            settlement.to_string(),
            street.to_string(),
        );
        self.run_store_work(move |service| {
            service.validate_sync(&source_id, &settlement, &street, allow_known)
        })
        .await
    }

    fn validate_sync(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        allow_known: bool,
    ) -> Result<(), Error> {
        self.require_enabled(source_id)?;
        if allow_known && self.known_street(source_id, settlement, street)? {
            return Ok(());
        }
        let membership = self.catalog_membership(source_id)?;
        let Some(membership) = membership.filter(|m| m.keys.is_some()) else {
            return Err(Error::new("FetchError", CATALOG_NOT_LOADED));
        };
        let settlements = membership.settlements.as_ref();
        if !settlements.is_some_and(|s| s.contains(settlement)) {
            return Err(Error::new(
                "CatalogMismatch",
                "Оберіть населений пункт із переліку постачальника",
            ));
        }
        let key = (settlement.to_string(), street.to_string());
        if !membership.keys.as_ref().is_some_and(|k| k.contains(&key)) {
            return Err(Error::new(
                "CatalogMismatch",
                "Оберіть вулицю із переліку цього населеного пункту",
            ));
        }
        Ok(())
    }

    /// Spawns a task that several callers await; `register` stores it before it runs.
    pub(crate) fn spawn_shared<T: Clone + Send + Sync + 'static>(
        &self,
        work: impl Future<Output = Result<T, Error>> + Send + 'static,
        register: impl FnOnce(&AddressService, Shared<T>),
    ) -> Shared<T> {
        let (send, result) = tokio::sync::watch::channel(None);
        let handle = spawn_task(async move {
            let out = work.await;
            send.send_replace(Some(out));
        });
        let shared = Shared {
            id: self.next_task_id(),
            result,
            abort: Arc::new(handle.abort_handle()),
        };
        register(self, shared.clone());
        shared
    }
}
