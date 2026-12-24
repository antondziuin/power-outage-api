//! Polling: manual checks, street polls, the background pass, regional re-projection and the
//! catalogue sweep's street requests.

use super::street::{Lookup, Rec, building_keys, strings};
use super::*;
use db_rs::port::api::sqlite_error;
use rusqlite::types::Value as Cell;

const ARCHIVED: &str = "Підписку архівовано";
const HOUSE_MISSING: &str =
    "Дані будинку тимчасово відсутні або неповні; очікуємо наступну перевірку";
pub(super) const DEFERRED: &str =
    "Постачальник тимчасово не відповідає; перевірку адреси відкладено";
const COVERED_SQL: &str = "SELECT 1 FROM address_subscriptions WHERE source_id=? AND settlement=?
                AND street=? AND enabled=1 AND archived=0 LIMIT 1";
const ALL_STREETS_SQL: &str = "SELECT source_id,settlement,street FROM address_street_heads
                    WHERE (source_id,settlement,street)>(?,?,?)
                    ORDER BY source_id,settlement,street LIMIT 20";
const SOURCE_STREETS_SQL: &str = "SELECT settlement,street FROM address_street_heads
                    WHERE source_id=? AND (settlement,street)>(?,?)
                    ORDER BY settlement,street LIMIT 20";
const PROJECTED_STATE_SQL: &str = "SELECT state_json FROM integration_addresses
                WHERE source_id=? AND settlement=? AND street=? AND building=?";
const SAVED_STATE_SQL: &str = "SELECT state_json FROM address_snapshots WHERE source_id=?
                    AND subscription_id=? ORDER BY id DESC LIMIT 1";

/// The arguments of `sweep_street(...)`.
pub struct SweepRequest<'a> {
    pub source_id: &'a str,
    pub settlement: &'a str,
    pub street: &'a str,
    pub allow_proxy: bool,
    pub eligible: Option<&'a (dyn Fn() -> Result<bool, Error> + Send + Sync)>,
    pub reset_proxy_session: bool,
}

/// An exact address: (source_id, settlement, street, building).
pub type Key = [String; 4];

/// The result dict of `sweep_street`.
pub type SweepResult = Dict;

/// The streets of a polling plan: (settlement, street) -> subscriptions, in poll order.
pub type Streets = IndexMap<(String, String), Vec<Record>>;

fn id_of(record: &Dict) -> Result<i64, Error> {
    int_field(record, "id")
}

fn same_street(record: &Dict, settlement: &str, street: &str) -> Result<bool, Error> {
    Ok(text_field(record, "settlement")? == settlement && text_field(record, "street")? == street)
}

impl AddressService {
    /// `await queue_subscription_poll(source_id, subscription_id)`: accept an admin check
    /// without waiting for the source lock or the provider.
    pub fn queue_subscription_poll(
        &self,
        source_id: &str,
        subscription_id: i64,
    ) -> Result<Dict, Error> {
        let source_id = self.parent.source(source_id)?.id;
        self.require_enabled(&source_id)?;
        let subscription = self.store(&source_id)?.subscription(subscription_id)?;
        if flag(&subscription, "archived")? {
            return Err(Error::new("AddressPollingDisabled", ARCHIVED));
        }
        if self.stopping() {
            return Err(Error::new(
                "AddressPollingDisabled",
                "Сервіс завершує роботу; повторіть перевірку пізніше",
            ));
        }
        let key = (
            source_id.clone(),
            text_field(&subscription, "settlement")?.to_string(),
            text_field(&subscription, "street")?.to_string(),
        );
        let already;
        let start = {
            let mut st = self.st();
            let active = st.active_streets.get(&key).cloned();
            already = active.is_some() || st.manual_pending.contains_key(&key);
            if let Some(active) = active {
                let mut active = lock(&active);
                active.1.insert(subscription_id);
                if !active
                    .0
                    .iter()
                    .any(|item| id_of(item).ok() == Some(subscription_id))
                {
                    active.0.push(subscription.clone());
                }
                false
            } else if let Some(pending) = st.manual_pending.get(&key) {
                lock(pending).insert(subscription_id);
                false
            } else {
                let queue = st.manual_queues.entry(source_id.clone()).or_default();
                if queue.len() >= MANUAL_POLL_QUEUE_LIMIT {
                    return Err(Error::new(
                        "AddressPollQueueFull",
                        "Черга перевірок джерела заповнена; повторіть запит пізніше",
                    ));
                }
                queue.push_back(key.clone());
                let pending = Arc::new(Mutex::new(py_set::IntSet::from_iter([subscription_id])));
                st.manual_pending.insert(key.clone(), pending);
                st.manual_workers.get(&source_id).is_none_or(Task::done)
            }
        };
        if start && let Some(me) = self.me() {
            let id = self.next_task_id();
            let source = source_id.clone();
            let handle = spawn_task(async move { me.manual_poll_worker(&source, id).await });
            self.st()
                .manual_workers
                .insert(source_id.clone(), Task { id, handle });
        }
        Ok(dict([
            ("source_id", s(&source_id)),
            ("subscription_id", int(subscription_id)),
            ("queued", PyValue::Bool(true)),
            (
                "poll_status",
                s(self.poll_status(&source_id, &subscription)?),
            ),
            ("already_queued", PyValue::Bool(already)),
        ]))
    }

    /// `_manual_poll_worker(source_id)`.
    async fn manual_poll_worker(self: Arc<Self>, source_id: &str, task_id: u64) {
        struct Exit<'a>(&'a AddressService, &'a str, u64);
        impl Drop for Exit<'_> {
            fn drop(&mut self) {
                let mut st = self.0.st();
                if st
                    .manual_workers
                    .get(self.1)
                    .is_some_and(|t| t.id == self.2)
                {
                    st.manual_workers.remove(self.1);
                    let drained: Vec<StreetKey> = st
                        .manual_queues
                        .get_mut(self.1)
                        .map(|q| q.drain(..).collect())
                        .unwrap_or_default();
                    for key in drained {
                        st.manual_pending.remove(&key);
                    }
                }
            }
        }
        let _exit = Exit(&self, source_id, task_id);
        while !self.stopping() {
            let key = {
                let mut st = self.st();
                let next = st
                    .manual_queues
                    .get_mut(source_id)
                    .and_then(VecDeque::pop_front);
                if next.is_none()
                    && st
                        .manual_workers
                        .get(source_id)
                        .is_some_and(|t| t.id == task_id)
                {
                    st.manual_workers.remove(source_id);
                }
                next
            };
            let Some(key) = key else {
                return;
            };
            self.manual_poll_one(source_id, &key).await;
        }
    }

    async fn manual_poll_one(&self, source_id: &str, key: &StreetKey) {
        struct Finally<'a>(&'a AddressService, &'a StreetKey, Option<Pending>);
        impl Drop for Finally<'_> {
            fn drop(&mut self) {
                let mut st = self.0.st();
                let current = st.manual_pending.get(self.1);
                let same = match (current, &self.2) {
                    (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                    (None, None) => true,
                    _ => false,
                };
                if same {
                    st.manual_pending.remove(self.1);
                }
            }
        }
        let first = self.st().manual_pending.get(key).cloned();
        let mut finally = Finally(self, key, first);
        let outcome = async {
            let lock = self.source_lock(source_id)?;
            let _guard = loop {
                let guard = lock.lock().await;
                if !self.st().manual_pending.contains_key(key) {
                    return Ok(());
                }
                let wait = self.paused_for(source_id);
                if wait == 0.0 {
                    break guard;
                }
                drop(guard);
                (self.env.loop_sleep)(wait).await;
            };
            finally.2 = self.st().manual_pending.get(key).cloned();
            let Some(requested) = finally.2.clone().filter(|r| !lock_set(r).is_empty()) else {
                return Ok(());
            };
            let requested = lock_set(&requested).clone();
            let (sid, set, st_name) = (source_id.to_string(), key.1.clone(), key.2.clone());
            let req_copy = requested.clone();
            let subscriptions = self
                .run_blocking_store(move |service| {
                    service.require_enabled(&sid)?;
                    let mut subscriptions = Vec::new();
                    for sub in service.store(&sid)?.subscriptions(false)? {
                        if same_street(&sub, &set, &st_name)?
                            && (flag(&sub, "enabled")? || req_copy.contains(id_of(&sub)?))
                        {
                            subscriptions.push(sub);
                        }
                    }
                    Ok(subscriptions)
                })
                .await?;
            if !subscriptions
                .iter()
                .any(|sub| id_of(sub).is_ok_and(|id| requested.contains(id)))
            {
                return Ok(());
            }
            self.poll_street_locked(source_id, &key.1, &key.2, subscriptions, BTreeSet::new())
                .await
                .map(|_| ())
        }
        .await;
        let Err(error) = outcome else {
            return;
        };
        let requested = finally
            .2
            .as_ref()
            .map(|r| lock_set(r).clone())
            .unwrap_or_default();
        let (sid, set, st_name, msg) = (
            source_id.to_string(),
            key.1.clone(),
            key.2.clone(),
            error.message.clone(),
        );
        let logged = self
            .run_blocking_store(move |service| {
                let Ok(store) = service.store(&sid) else {
                    return Ok(false);
                };
                for id in requested.iter() {
                    let Ok(current) = store.subscription(id) else {
                        continue;
                    };
                    let same = same_street(&current, &set, &st_name).unwrap_or(false);
                    let differs = !py_ops::is_str(current.get("last_error"), &msg);
                    if !flag(&current, "archived").unwrap_or(true) && same && differs {
                        let _ = store.record_check(id, Some(&msg), None, false);
                    }
                }
                Ok(true)
            })
            .await
            .unwrap_or(false);
        if !logged {
            return;
        }
        self.log(
            log::Level::Warn,
            &format!("Фонову ручну перевірку адреси {source_id} не завершено: {error}"),
        );
    }

    /// `await _poll_street_locked(source_id, settlement, street, subscriptions, forced=...)`
    /// (the caller holds the source lock).
    pub async fn poll_street_locked(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        subscriptions: Vec<Record>,
        forced: BTreeSet<i64>,
    ) -> Result<Dict, Error> {
        self.require_provider_ready(source_id)?;
        let key = (
            source_id.to_string(),
            settlement.to_string(),
            street.to_string(),
        );
        let active: Active = Arc::new(Mutex::new((subscriptions, forced)));
        self.st()
            .active_streets
            .insert(key.clone(), Arc::clone(&active));
        struct Clear<'a>(&'a AddressService, StreetKey);
        impl Drop for Clear<'_> {
            fn drop(&mut self) {
                self.0.st().active_streets.remove(&self.1);
            }
        }
        let _clear = Clear(self, key.clone());
        let pending = self.st().manual_pending.remove(&key);
        if let Some(pending) = pending {
            let pending = lock_set(&pending).clone();
            if !pending.is_empty() {
                let (sid, set, st) = (
                    source_id.to_string(),
                    settlement.to_string(),
                    street.to_string(),
                );
                let found = self
                    .run_store_work(move |service| {
                        service.pending_street_subscriptions(&sid, &set, &st, &pending)
                    })
                    .await?;
                let mut active = lock(&active);
                for current in found {
                    let id = id_of(&current)?;
                    active.1.insert(id);
                    if !active.0.iter().any(|item| id_of(item).ok() == Some(id)) {
                        active.0.push(current);
                    }
                }
            }
        }
        self.poll_street_body(&key, &active).await
    }

    fn pending_street_subscriptions(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        pending: &py_set::IntSet,
    ) -> Result<Vec<Record>, Error> {
        let store = self.store(source_id)?;
        let mut result = Vec::new();
        for id in pending.iter() {
            let current = match store.subscription(id) {
                Err(e) if e.class == "KeyError" => continue,
                other => other?,
            };
            if !flag(&current, "archived")? && same_street(&current, settlement, street)? {
                result.push(current);
            }
        }
        Ok(result)
    }

    async fn poll_street_body(&self, key: &StreetKey, active: &Active) -> Result<Dict, Error> {
        let (source_id, settlement, street) = (&key.0, &key.1, &key.2);
        let attempt = async {
            let subscriptions = lock(active).0.clone();
            let lookup = Lookup {
                allow_known: true,
                buildings: self.targeted_buildings(
                    source_id,
                    settlement,
                    street,
                    &subscriptions,
                )?,
                ..Lookup::new(true)
            };
            let record = match self
                .lookup_locked(source_id, settlement, street, lookup)
                .await
            {
                Err(e)
                    if e.is("ValueError")
                        && !e.is("AddressPollingDisabled")
                        && !e.is("AddressUnavailable") =>
                {
                    return Err(Error::new(
                        "AddressUnavailable",
                        format!("Адресу не знайдено в поточному довіднику постачальника ({e})"),
                    ));
                }
                other => other?,
            };
            let record = record
                .ok_or_else(|| Error::new("TypeError", "'NoneType' object is not subscriptable"))?;
            building_keys(field(&record.map, "raw")?)?;
            Ok(record)
        }
        .await;
        let record = match attempt {
            Err(e) if e.is_exception() => {
                let current = lock(active).0.clone();
                self.st().active_streets.remove(key);
                let (sid, set, st, cur_copy, msg) = (
                    source_id.to_string(),
                    settlement.to_string(),
                    street.to_string(),
                    current.clone(),
                    e.message.clone(),
                );
                self.run_store_work(move |service| {
                    service.record_polled_street_failure(&sid, &set, &st, &cur_copy, &msg)
                })
                .await?;
                self.sync_group_references(source_id, &current, true)
                    .await?;
                return Err(e);
            }
            other => other?,
        };
        let (current, forced) = lock(active).clone();
        self.st().active_streets.remove(key);
        let (sid, cur_copy) = (source_id.to_string(), current.clone());
        let report = self
            .run_store_work(move |service| {
                service.save_polled_subscriptions(&sid, &cur_copy, &forced, &record)
            })
            .await?;
        self.sync_group_references(source_id, &current, true)
            .await?;
        Ok(report)
    }

    /// `_targeted_buildings(...)`: the houses of a targeted check, or `None` for the street.
    fn targeted_buildings(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        subscriptions: &[Record],
    ) -> Result<Option<Vec<String>>, Error> {
        let Some(class) = Self::client_class(&self.parent.source(source_id)?) else {
            return Ok(None);
        };
        let targeted = match self.client_of(source_id) {
            Some(client) => client.targeted_lookup(),
            None => class.targeted_lookup(),
        };
        if !targeted {
            return Ok(None);
        }
        let mut buildings = BTreeSet::new();
        for sub in subscriptions {
            buildings.insert(text_field(sub, "building")?.to_string());
        }
        let buildings: Vec<String> = buildings.into_iter().collect();
        if self.settings().address_subscriptions_only {
            return Ok(Some(buildings).filter(|b| !b.is_empty()));
        }
        let key = (
            source_id.to_string(),
            settlement.to_string(),
            street.to_string(),
        );
        let full = self.st().full_street_checks.get(&key).copied();
        match full {
            Some(full) if !buildings.is_empty() && self.clock() - full < FULL_STREET_REFRESH => {
                Ok(Some(buildings))
            }
            _ => Ok(None),
        }
    }

    fn record_polled_street_failure(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        subscriptions: &[Record],
        error: &str,
    ) -> Result<(), Error> {
        self.integration_store
            .mark_street_stale(source_id, settlement, street)?;
        let store = self.store(source_id)?;
        store.record_street_attempt(settlement, street, Some(error), None)?;
        for subscription in subscriptions {
            store.record_check(id_of(subscription)?, Some(error), None, false)?;
        }
        Ok(())
    }

    fn save_polled_subscriptions(
        &self,
        source_id: &str,
        subscriptions: &[Record],
        forced: &BTreeSet<i64>,
        record: &Rec,
    ) -> Result<Dict, Error> {
        let store = self.store(source_id)?;
        let (mut results, mut errors) = (Vec::new(), Vec::new());
        let observed = match record.map.get("observed_buildings") {
            Some(value) => strings(value)?,
            None => Vec::new(),
        };
        for subscription in subscriptions {
            let current = store.subscription(id_of(subscription)?)?;
            let id = id_of(&current)?;
            if flag(&current, "archived")? || (!flag(&current, "enabled")? && !forced.contains(&id))
            {
                continue;
            }
            let building = text_field(&current, "building")?;
            let saved = match observed.iter().any(|b| b == building) {
                false => Err(Error::temporary(HOUSE_MISSING, "invalid_buildings")),
                true => self.save_subscription_state(source_id, &current, &record.map, true),
            };
            match saved {
                Ok(saved) => results.push(saved),
                Err(e) if e.is_exception() => {
                    store.record_check(id, Some(&e.message), None, false)?;
                    errors.push(PyValue::Dict(dict([
                        ("subscription_id", int(id)),
                        ("error", s(&e.message)),
                    ])));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(dict([
            ("results", PyValue::List(results)),
            ("errors", PyValue::List(errors)),
        ]))
    }

    /// `_sync_group_references(...)`: references of Kyiv houses after a check.
    async fn sync_group_references(
        &self,
        source_id: &str,
        subscriptions: &[Record],
        allow_lookup: bool,
    ) -> Result<(), Error> {
        if source_id != "dtek-kyiv" || !self.parent.source(source_id)?.enabled {
            return Ok(());
        }
        for subscription in subscriptions {
            let (sid, sub_copy) = (source_id.to_string(), subscription.clone());
            let prepared = self
                .run_store_work(move |service| service.polled_reference_state(&sid, &sub_copy))
                .await?;
            let Some((key, state)) = prepared else {
                continue;
            };
            let confirmed =
                address_schedule_fallback_rs::port::api::confirmed_groups(state.as_ref())?;
            if allow_lookup && !confirmed && self.settings().group_lookup_enabled {
                match self.group_lookup.resolve(&key).await {
                    Err(e) if e.is_exception() => self.log(
                        log::Level::Warn,
                        "Резервну чергу будинку не підтверджено; очікуємо наступну перевірку",
                    ),
                    other => other?,
                }
            }
            let (sid, sub_id) = (source_id.to_string(), id_of(subscription)?);
            self.run_store_work(move |service| {
                if service.parent.source(&sid)?.enabled && service.still_polled(&sid, sub_id)? {
                    service
                        .integration_store
                        .materialize_reference(&key, true, None)?;
                }
                Ok(())
            })
            .await?;
        }
        Ok(())
    }

    fn polled_reference_state(
        &self,
        source_id: &str,
        subscription: &Dict,
    ) -> Result<Option<(Key, Option<PyValue>)>, Error> {
        if !self.parent.source(source_id)?.enabled
            || !self.still_polled(source_id, id_of(subscription)?)?
        {
            return Ok(None);
        }
        let key = [
            source_id.to_string(),
            text_field(subscription, "settlement")?.to_string(),
            text_field(subscription, "street")?.to_string(),
            text_field(subscription, "building")?.to_string(),
        ];
        let id = id_of(subscription)?;
        let state = self.parent.db.snapshot_read(|conn| {
            let one =
                |sql: &str, params: &[&dyn rusqlite::ToSql]| -> Result<Option<Cell>, PyError> {
                    let mut statement = conn.prepare(sql).map_err(sqlite_error)?;
                    let mut rows = statement.query(params).map_err(sqlite_error)?;
                    match rows.next().map_err(sqlite_error)? {
                        None => Ok(None),
                        Some(row) => Ok(Some(row.get::<_, Cell>(0).map_err(sqlite_error)?)),
                    }
                };
            let params: [&dyn rusqlite::ToSql; 4] = [&key[0], &key[1], &key[2], &key[3]];
            let projected = one(PROJECTED_STATE_SQL, &params)?;
            let mut state = match &projected {
                Some(cell) => address_state_codec_rs::port::api::state(stored(cell))?,
                None => None,
            };
            if state.is_none() {
                let saved = one(SAVED_STATE_SQL, &[&key[0], &id])?;
                state = match saved {
                    None => None,
                    Some(Cell::Text(text)) => Some(db_rs::port::api::loads(&text)?),
                    Some(Cell::Null) => {
                        return Err(PyError::new(
                            "TypeError",
                            "the JSON object must be str, bytes or bytearray, not NoneType",
                        ));
                    }
                    Some(other) => Some(catalog::cell_value(other)),
                };
            }
            Ok(state)
        })?;
        Ok(Some((key, state)))
    }

    /// `await refresh_subscription(source_id, subscription_id)`: one street check with the
    /// detail view.
    pub async fn refresh_subscription(
        &self,
        source_id: &str,
        subscription_id: i64,
    ) -> Result<Dict, Error> {
        self.require_enabled(source_id)?;
        let lock = self.source_lock(source_id)?;
        let _guard = lock.lock().await;
        let sid = source_id.to_string();
        let (settlement, street, subscriptions) = self
            .run_blocking_store(move |service| {
                let store = service.store(&sid)?;
                let subscription = store.subscription(subscription_id)?;
                if flag(&subscription, "archived")? {
                    return Err(Error::new("AddressPollingDisabled", ARCHIVED));
                }
                let (settlement, street) = (
                    text_field(&subscription, "settlement")?.to_string(),
                    text_field(&subscription, "street")?.to_string(),
                );
                let mut subscriptions = Vec::new();
                for sub in store.subscriptions(false)? {
                    if flag(&sub, "enabled")? && same_street(&sub, &settlement, &street)? {
                        subscriptions.push(sub);
                    }
                }
                if !subscriptions
                    .iter()
                    .any(|sub| id_of(sub).ok() == Some(subscription_id))
                {
                    subscriptions.push(subscription);
                }
                Ok((settlement, street, subscriptions))
            })
            .await?;
        let forced = BTreeSet::from([subscription_id]);
        let polled = self
            .poll_street_locked(source_id, &settlement, &street, subscriptions, forced)
            .await;
        let mut report = match polled {
            Err(e) if e.class == "TemporaryAddressUnavailable" => {
                let sid = source_id.to_string();
                let mut detail = self
                    .run_blocking_store(move |service| service.detail(&sid, subscription_id))
                    .await?;
                if matches!(detail.get("snapshot"), None | Some(PyValue::Null)) {
                    return Err(e);
                }
                let poll = dict([
                    ("results", PyValue::List(Vec::new())),
                    ("errors", PyValue::List(Vec::new())),
                    ("waiting_for_provider", PyValue::Bool(true)),
                ]);
                detail.insert("poll".into(), PyValue::Dict(poll));
                return Ok(detail);
            }
            other => other?,
        };
        let sid = source_id.to_string();
        let mut detail = self
            .run_blocking_store(move |service| service.detail(&sid, subscription_id))
            .await?;
        let error = match detail.get("subscription") {
            Some(PyValue::Dict(sub)) => sub.get("last_error").cloned().unwrap_or(PyValue::Null),
            _ => PyValue::Null,
        };
        if error.truthy() {
            if matches!(detail.get("snapshot"), None | Some(PyValue::Null)) {
                return Err(Error::new("AddressUnavailable", error.py_str()));
            }
            report.insert("waiting_for_provider".into(), PyValue::Bool(true));
        }
        detail.insert("poll".into(), PyValue::Dict(report));
        Ok(detail)
    }

    /// `street_covered(...)`: an active subscription or a valid integration watch.
    pub fn street_covered(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
    ) -> Result<bool, Error> {
        let subscribed = self.parent.db.read(|conn| {
            let mut statement = conn.prepare(COVERED_SQL).map_err(sqlite_error)?;
            let mut rows = statement
                .query([source_id, settlement, street])
                .map_err(sqlite_error)?;
            Ok(rows.next().map_err(sqlite_error)?.is_some())
        })?;
        if subscribed {
            return Ok(true);
        }
        Ok(!self.settings().address_subscriptions_only
            && self
                .integration_store
                .watches_street(source_id, settlement, street)?)
    }

    /// `await sweep_street(...)`: one catalogue-sweep observation of a street.
    pub async fn sweep_street(&self, request: SweepRequest<'_>) -> Result<SweepResult, Error> {
        let (settlement, street) = (request.settlement, request.street);
        let source_id = self.parent.source(request.source_id)?.id;
        let store = self.store(&source_id)?;
        let result = dict([
            ("settlement", s(settlement)),
            ("street", s(street)),
            ("requested", PyValue::Bool(false)),
            ("error", PyValue::Null),
            ("houses", int(0)),
            ("new_houses", int(0)),
            ("grouped_houses", int(0)),
            ("invalid_houses", int(0)),
            ("new_street", PyValue::Bool(false)),
            ("checked_at", PyValue::Null),
            ("duration", PyValue::Float(0.0)),
        ]);
        let done = |mut result: Dict, items: Vec<(&str, PyValue)>| {
            for (k, v) in items {
                result.insert(k.to_string(), v);
            }
            Ok(result)
        };
        let lock = self.source_lock(&source_id)?;
        let guard = lock.lock().await;
        if self.stopping() {
            return done(result, vec![("outcome", s("stopping"))]);
        }
        if let Err(e) = self.require_enabled(&source_id) {
            if !e.is("ValueError") {
                return Err(e);
            }
            return done(
                result,
                vec![("outcome", s("source_disabled")), ("error", s(&e.message))],
            );
        }
        if self.paused_for(&source_id) > 0.0 {
            return done(result, vec![("outcome", s("provider_paused"))]);
        }
        if let Some(eligible) = request.eligible
            && !self.store_work(eligible)?
        {
            return done(result, vec![("outcome", s("skipped"))]);
        }
        let using_proxy = self.client_of(&source_id).is_some_and(|c| c.using_proxy());
        if !request.allow_proxy && !request.reset_proxy_session && using_proxy {
            return done(result, vec![("outcome", s("proxy_session"))]);
        }
        let (set, st) = (settlement.to_string(), street.to_string());
        let store_copy = Arc::clone(&store);
        let (new_street, known) = self
            .run_store_work(move |_| {
                let checked = store_copy.street_checked_at(&set, &st)?;
                let known: HashSet<String> = store_copy
                    .cached_building_keys(&set, &st)?
                    .into_iter()
                    .collect();
                Ok((matches!(checked, None | Some(PyValue::Null)), known))
            })
            .await?;
        let started = self.clock();
        let lookup = Lookup {
            allow_known: true,
            allow_proxy: request.allow_proxy,
            trip_breaker: false,
            ..Lookup::new(true)
        };
        let record = match self
            .lookup_locked(&source_id, settlement, street, lookup)
            .await
        {
            Err(e) if e.is("AddressPollingDisabled") => {
                return done(
                    result,
                    vec![("outcome", s("source_disabled")), ("error", s(&e.message))],
                );
            }
            Err(e) if e.is("CatalogMismatch") => {
                return done(
                    result,
                    vec![("outcome", s("not_in_catalog")), ("error", s(&e.message))],
                );
            }
            Err(e) if e.class == "TemporaryAddressUnavailable" => {
                let duration = PyValue::Float(self.clock() - started);
                let kind = s(e.kind.unwrap_or("invalid_buildings"));
                let items = vec![
                    ("outcome", kind),
                    ("requested", PyValue::Bool(true)),
                    ("error", s(&e.message)),
                    ("duration", duration),
                ];
                return done(result, items);
            }
            Err(e) if e.is("FetchError") => {
                let duration = PyValue::Float(self.clock() - started);
                let items = vec![
                    ("outcome", s("transport")),
                    ("requested", PyValue::Bool(true)),
                    ("error", s(&e.message)),
                    ("duration", duration),
                ];
                return done(result, items);
            }
            other => other?,
        };
        let duration = self.clock() - started;
        drop(guard);
        let record = record
            .ok_or_else(|| Error::new("TypeError", "'NoneType' object is not subscriptable"))?;
        let data = py_ops::item(field(&record.map, "raw")?, "data")?;
        let observed = match record.map.get("observed_buildings") {
            Some(v) if v.truthy() => strings(v)?,
            _ => Vec::new(),
        };
        let size = match data {
            PyValue::Dict(map) => map.len(),
            other => py_ops::iterate(other)?.len(),
        };
        let invalid =
            i64::try_from(size).unwrap_or(i64::MAX) - i64::try_from(observed.len()).unwrap_or(0);
        let distinct: HashSet<&String> = observed.iter().collect();
        let new_houses = distinct.iter().filter(|b| !known.contains(**b)).count();
        let mut grouped = 0;
        for building in &observed {
            if !entry_groups(py_ops::get(data, building)?).is_empty() {
                grouped += 1;
            }
        }
        let count = |n: usize| int(i64::try_from(n).unwrap_or(i64::MAX));
        let outcome = if invalid != 0 { "partial" } else { "ok" };
        done(
            result,
            vec![
                ("outcome", s(outcome)),
                ("requested", PyValue::Bool(true)),
                ("houses", count(observed.len())),
                ("new_houses", count(new_houses)),
                ("grouped_houses", count(grouped)),
                ("invalid_houses", int(invalid)),
                ("new_street", PyValue::Bool(new_street)),
                ("checked_at", field(&record.map, "last_checked_at")?.clone()),
                ("duration", PyValue::Float(duration)),
            ],
        )
    }

    /// `await poll_once()`: one background pass over every polled street.
    pub async fn poll_once(&self) -> Result<Dict, Error> {
        let grouped = self
            .run_store_work(|service| service.polling_plan())
            .await?;
        let mut detached = 0;
        for (source_id, source) in self.parent.sources() {
            if source.enabled && self.supported(&source_id)? && !grouped.contains_key(&source_id) {
                self.pace_plan(&source_id, 0);
                detached += self.sync_regional(&source_id, &IndexMap::new()).await?;
            }
        }
        self.run_store_work(|service| {
            let days = service.settings().integration_event_retention_days;
            service.integration_store.prune_events(days)?;
            Ok(())
        })
        .await?;
        let polls = grouped
            .iter()
            .map(|(source_id, streets)| self.poll_source(source_id, streets));
        let reports = futures::future::join_all(polls).await;
        let mut enabled = Vec::new();
        for (source_id, source) in self.parent.sources() {
            if source.enabled && self.supported(&source_id)? {
                enabled.push(source_id);
            }
        }
        self.maintain_journal(&enabled).await;
        let mut results = Vec::new();
        let (mut recomputed, mut deferred) = (detached, 0);
        for report in reports {
            let (found, r, d) = report?;
            results.extend(found);
            recomputed += r;
            deferred += d;
        }
        let streets: usize = grouped.values().map(IndexMap::len).sum();
        Ok(dict([
            ("streets", int(i64::try_from(streets).unwrap_or(i64::MAX))),
            ("results", PyValue::List(results)),
            ("recomputed", int(recomputed)),
            ("deferred", int(deferred)),
        ]))
    }

    /// `_polling_plan()`: the streets of every source to poll, the longest unchecked first.
    pub fn polling_plan(&self) -> Result<IndexMap<String, Streets>, Error> {
        let settings = self.settings();
        self.integration_store
            .expire_states(settings.integration_state_max_age_seconds, 1000)?;
        self.polling_plan_for(None)
    }

    fn polling_plan_for(&self, only: Option<&str>) -> Result<IndexMap<String, Streets>, Error> {
        let settings = self.settings();
        let mut grouped: IndexMap<String, Streets> = IndexMap::new();
        let sources = self.parent.sources();
        for (source_id, source) in &sources {
            if only.is_some_and(|id| id != source_id)
                || !source.enabled
                || !self.supported(source_id)?
            {
                continue;
            }
            for subscription in self.store(source_id)?.subscriptions(false)? {
                if flag(&subscription, "enabled")? {
                    let street = (
                        text_field(&subscription, "settlement")?.to_string(),
                        text_field(&subscription, "street")?.to_string(),
                    );
                    let streets = grouped.entry(source_id.clone()).or_default();
                    streets.entry(street).or_default().push(subscription);
                }
            }
        }
        if !settings.address_subscriptions_only {
            for watch in self.integration_store.watched_streets()? {
                if only.is_some_and(|id| id != watch.source_id) {
                    continue;
                }
                let enabled = sources.get(&watch.source_id).is_some_and(|s| s.enabled);
                if enabled && self.supported(&watch.source_id)? {
                    let streets = grouped.entry(watch.source_id.clone()).or_default();
                    streets.entry((watch.settlement, watch.street)).or_default();
                }
            }
        }
        for (source_id, streets) in grouped.iter_mut() {
            let store = self.store(source_id)?;
            let mut keyed = Vec::new();
            for (street, subs) in streets.drain(..) {
                let checked = match store.street_attempted_at(&street.0, &street.1)? {
                    Some(v) if v.truthy() => Some(v),
                    _ => store.street_checked_at(&street.0, &street.1)?,
                };
                let order = match checked.as_ref() {
                    None | Some(PyValue::Null) => (0, i128::MIN),
                    Some(PyValue::Str(text)) => {
                        match py_datetime::fromisoformat(&text.replace('Z', "+00:00")) {
                            Some((local, offset)) => (
                                1,
                                i128::from(
                                    py_datetime::Naive(local.0 - offset.unwrap_or(0)).unix_us(),
                                ),
                            ),
                            None => (0, i128::MIN),
                        }
                    }
                    Some(other) => return Err(py_ops::no_attribute(other, "replace").into()),
                };
                keyed.push((order, street, subs));
            }
            keyed.sort_by_key(|item| item.0);
            *streets = keyed.into_iter().map(|(_, k, v)| (k, v)).collect();
        }
        Ok(grouped)
    }

    /// `_maintain_journal(source_ids)`: a failure does not stop polling. Offloaded off Tokio
    /// workers via `run_store_work` because zlib dictionary training is CPU- and SQLite-heavy.
    pub(super) async fn maintain_journal(&self, source_ids: &[String]) {
        let ids = source_ids.to_vec();
        let outcome = self
            .run_store_work(move |service| {
                service.integration_store.maintain_journal_codec(&ids)?;
                Ok(())
            })
            .await;
        if let Err(e) = outcome {
            let _ = e;
            self.log(
                log::Level::Error,
                "Не вдалося оновити словники стиснення журналу інтеграцій",
            );
        }
    }

    pub(super) async fn poll_region(&self, source_id: &str) -> Result<(), Error> {
        if !self.parent.source(source_id)?.enabled || !self.supported(source_id)? {
            return Ok(());
        }
        let id = source_id.to_string();
        let mut plan = self
            .run_store_work(move |svc| svc.polling_plan_for(Some(&id)))
            .await?;
        if let Some(streets) = plan.shift_remove(source_id) {
            self.poll_source(source_id, &streets).await?;
        } else {
            self.pace_plan(source_id, 0);
            self.sync_regional(source_id, &IndexMap::new()).await?;
        }
        Ok(())
    }

    async fn poll_source(
        &self,
        source_id: &str,
        streets: &Streets,
    ) -> Result<(Vec<PyValue>, i64, i64), Error> {
        let (mut results, mut recomputed, mut deferred) = (Vec::new(), 0, 0);
        self.pace_plan(source_id, streets.len());
        for ((settlement, street), subscriptions) in streets {
            recomputed += self.sync_regional(source_id, streets).await?;
            let lock = self.source_lock(source_id)?;
            let _guard = lock.lock().await;
            let (sid, set, st, subs) = (
                source_id.to_string(),
                settlement.to_string(),
                street.to_string(),
                subscriptions.clone(),
            );
            let (active, due) = self
                .run_store_work(move |service| {
                    service.street_poll_eligibility(&sid, &set, &st, &subs)
                })
                .await?;
            if !due {
                self.sync_group_references(source_id, &active, false)
                    .await?;
                continue;
            }
            if self.paused_for(source_id) != 0.0 {
                let (sid, set, st, act) = (
                    source_id.to_string(),
                    settlement.to_string(),
                    street.to_string(),
                    active.clone(),
                );
                self.run_store_work(move |service| {
                    service
                        .integration_store
                        .mark_street_stale(&sid, &set, &st)?;
                    service.defer(&sid, &act)
                })
                .await?;
                self.sync_group_references(source_id, &active, true).await?;
                deferred += i64::try_from(active.len()).unwrap_or(i64::MAX);
                continue;
            }
            match self
                .poll_street_locked(source_id, settlement, street, active, BTreeSet::new())
                .await
            {
                Ok(report) => results.push(PyValue::Dict(report)),
                Err(e) if e.is_exception() => self.log(
                    log::Level::Warn,
                    &format!("Адресні дані {source_id}, {settlement}, {street}: {e}"),
                ),
                Err(e) => return Err(e),
            }
        }
        Ok((results, recomputed, deferred))
    }

    /// `_poll_source(source_id, streets)` (the tests call it with a plan's streets).
    pub async fn poll_source_report(
        &self,
        source_id: &str,
        streets: &Streets,
    ) -> Result<Dict, Error> {
        let (results, recomputed, deferred) = self.poll_source(source_id, streets).await?;
        Ok(dict([
            ("results", PyValue::List(results)),
            ("recomputed", int(recomputed)),
            ("deferred", int(deferred)),
        ]))
    }

    fn street_poll_eligibility(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        subscriptions: &[Record],
    ) -> Result<(Vec<Record>, bool), Error> {
        let mut active = Vec::new();
        for subscription in subscriptions {
            if self.still_polled(source_id, id_of(subscription)?)? {
                active.push(subscription.clone());
            }
        }
        let watched = !self.settings().address_subscriptions_only
            && self
                .integration_store
                .watches_street(source_id, settlement, street)?;
        let due =
            (!active.is_empty() || watched) && self.street_due(source_id, settlement, street)?;
        Ok((active, due))
    }

    /// `_sync_regional(source_id, streets)`: recompute a source's addresses after a new
    /// regional snapshot; the count of polled addresses recomputed.
    async fn sync_regional(&self, source_id: &str, streets: &Streets) -> Result<i64, Error> {
        let database = self.parent.database(source_id)?;
        let regional_id = self
            .run_store_work(move |_| Ok(database.latest_snapshot_id()?))
            .await?;
        {
            let mut st = self.st();
            if st.regional_seen.get(source_id) == Some(&regional_id) {
                return Ok(0);
            }
            st.regional_seen.insert(source_id.to_string(), regional_id);
            st.reference_sources.insert(source_id.to_string());
        }
        self.feed_wakeup.send_replace(true);
        let mut count = 0;
        for ((settlement, street), subscriptions) in streets {
            let lock = self.source_lock(source_id)?;
            let guard = lock.lock().await;
            let (sid, set, st, subs) = (
                source_id.to_string(),
                settlement.to_string(),
                street.to_string(),
                subscriptions.clone(),
            );
            count += self
                .run_store_work(move |service| {
                    let mut active = Vec::new();
                    for subscription in &subs {
                        if service.still_polled(&sid, id_of(subscription)?)? {
                            active.push(subscription.clone());
                        }
                    }
                    service.recompute_street(&sid, &set, &st, &active)
                })
                .await?;
            drop(guard);
            (self.env.loop_sleep)(0.0).await;
        }
        let start = {
            let mut st = self.st();
            st.reprojection_skip
                .insert(source_id.to_string(), streets.keys().cloned().collect());
            st.backfill_task.as_ref().is_none_or(Task::done)
        };
        if start {
            self.start_reprojection(source_id);
        }
        Ok(count)
    }

    /// `_start_reprojection(source_id)`.
    pub(crate) fn start_reprojection(&self, source_id: &str) {
        let Some(me) = self.me() else {
            return;
        };
        let mut st = self.st();
        if st.stopping {
            return;
        }
        *st.reprojection_requests
            .entry(source_id.to_string())
            .or_default() += 1;
        if st.reprojections.get(source_id).is_some_and(|t| !t.done()) {
            return;
        }
        let id = self.next_task_id();
        let source = source_id.to_string();
        let handle = spawn_task(async move { me.reproject(&source, id).await });
        st.reprojections
            .insert(source_id.to_string(), Task { id, handle });
    }

    async fn reproject(self: Arc<Self>, source_id: &str, task_id: u64) {
        struct Exit<'a>(&'a AddressService, &'a str, u64);
        impl Drop for Exit<'_> {
            fn drop(&mut self) {
                let mut st = self.0.st();
                if st.reprojections.get(self.1).is_some_and(|t| t.id == self.2) {
                    st.reprojections.remove(self.1);
                }
            }
        }
        let _exit = Exit(&self, source_id, task_id);
        match self.reproject_rounds(source_id, task_id).await {
            Err(e) if e.is_exception() => self.log(
                log::Level::Error,
                &format!(
                    "[{source_id}] Не вдалося перерахувати збережені адреси за регіональним знімком"
                ),
            ),
            _ => {}
        }
    }

    async fn reproject_rounds(&self, source_id: &str, task_id: u64) -> Result<(), Error> {
        let database = self.parent.database(source_id)?;
        while !self.stopping() {
            let requested = self.requests(source_id);
            let db_copy = Arc::clone(&database);
            let snapshot = self
                .run_store_work(move |_| Ok(db_copy.latest_snapshot_id()?))
                .await?;
            let mut last = (String::new(), String::new());
            let mut newer = false;
            let mut started = (self.env.perf_counter)();
            while !newer {
                let (sid, after) = (source_id.to_string(), last.clone());
                let page = self
                    .run_store_work(move |service| service.saved_streets_page(Some(&sid), &after))
                    .await?;
                if page.is_empty() {
                    break;
                }
                for row in page {
                    last = (row[0].clone(), row[1].clone());
                    let skip = self
                        .st()
                        .reprojection_skip
                        .get(source_id)
                        .is_some_and(|s| s.contains(&last));
                    if skip {
                        continue;
                    }
                    let lock = self.source_lock(source_id)?;
                    let guard = lock.lock().await;
                    let (sid, set, st) = (source_id.to_string(), last.0.clone(), last.1.clone());
                    match self
                        .run_store_work(move |service| {
                            service.recompute_street(&sid, &set, &st, &[])
                        })
                        .await
                    {
                        Err(e) if e.is_exception() => self.log(
                            log::Level::Warn,
                            &format!(
                                "[{source_id}] Перерахунок збереженої вулиці не вдався ({})",
                                e.class
                            ),
                        ),
                        other => {
                            other?;
                        }
                    }
                    drop(guard);
                    if (self.env.perf_counter)() - started >= REPROJECTION_SLICE {
                        (self.env.loop_sleep)(0.0).await;
                        started = (self.env.perf_counter)();
                    }
                }
                let db_copy = Arc::clone(&database);
                newer = self
                    .run_store_work(move |_| Ok(db_copy.latest_snapshot_id()?))
                    .await?
                    != snapshot
                    || self.requests(source_id) != requested;
            }
            {
                let mut st = self.st();
                if st
                    .reprojection_requests
                    .get(source_id)
                    .copied()
                    .unwrap_or(0)
                    != requested
                {
                    newer = true;
                } else if !newer
                    && st
                        .reprojections
                        .get(source_id)
                        .is_some_and(|t| t.id == task_id)
                {
                    st.reprojections.remove(source_id);
                }
            }
            if !newer {
                return Ok(());
            }
        }
        Ok(())
    }

    fn requests(&self, source_id: &str) -> i64 {
        self.st()
            .reprojection_requests
            .get(source_id)
            .copied()
            .unwrap_or(0)
    }

    /// `_saved_streets_page(source_id, last)`: the next 20 saved streets (of every source when
    /// `source_id` is `None`).
    pub(crate) fn saved_streets_page(
        &self,
        source_id: Option<&str>,
        last: &(String, String),
    ) -> Result<Vec<Vec<String>>, Error> {
        self.streets_page(source_id, &[last.0.as_str(), last.1.as_str()])
    }

    pub(crate) fn streets_page(
        &self,
        source_id: Option<&str>,
        last: &[&str],
    ) -> Result<Vec<Vec<String>>, Error> {
        Ok(self.parent.db.read(|conn| {
            let (sql, params): (&str, Vec<&str>) = match source_id {
                None => (ALL_STREETS_SQL, last.to_vec()),
                Some(id) => (SOURCE_STREETS_SQL, [&[id][..], last].concat()),
            };
            let mut statement = conn.prepare(sql).map_err(sqlite_error)?;
            let width = statement.column_count();
            let rows = statement
                .query_map(rusqlite::params_from_iter(params), |r| {
                    (0..width)
                        .map(|i| r.get::<_, String>(i))
                        .collect::<Result<Vec<_>, _>>()
                })
                .map_err(sqlite_error)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(sqlite_error)
        })?)
    }

    /// `_street_due(...)`: whether the background pass asks for the street again.
    pub fn street_due(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
    ) -> Result<bool, Error> {
        let interval = self.settings().address_refresh_interval;
        if interval <= 0.0 {
            return Ok(true);
        }
        let store = self.store(source_id)?;
        let checked = match store.street_attempted_at(settlement, street)? {
            Some(v) if v.truthy() => Some(v),
            _ => store.street_checked_at(settlement, street)?,
        };
        let text = match checked.as_ref() {
            None | Some(PyValue::Null) => return Ok(true),
            Some(PyValue::Str(text)) => text.clone(),
            Some(other) => {
                return Err(Error::new(
                    "TypeError",
                    format!(
                        "fromisoformat: argument must be str, not {}",
                        other.type_name()
                    ),
                ));
            }
        };
        Ok(total_seconds(age_us(self.now(), &text)?) >= interval)
    }

    /// `_defer(source_id, subscriptions)`: mark checks deferred by the breaker once.
    fn defer(&self, source_id: &str, subscriptions: &[Record]) -> Result<(), Error> {
        let store = self.store(source_id)?;
        for subscription in subscriptions {
            let current = store.subscription(id_of(subscription)?)?;
            if !flag(&current, "last_error")? {
                store.record_check(id_of(&current)?, Some(DEFERRED), None, false)?;
            }
        }
        Ok(())
    }

    /// `_recompute_street(...)`: addresses from the saved street answer and a new regional
    /// snapshot.
    pub(crate) fn recompute_street(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        subscriptions: &[Record],
    ) -> Result<i64, Error> {
        let Some(record) = self
            .store(source_id)?
            .latest_street_response(settlement, street)?
        else {
            return Ok(0);
        };
        self.project_street(source_id, settlement, street, &record, false, true)?;
        let mut count = 0;
        for subscription in subscriptions {
            match self.save_subscription_state(source_id, subscription, &record, false) {
                Ok(_) => count += 1,
                Err(e) if e.is_exception() => {
                    let id = subscription
                        .get("id")
                        .map(PyValue::py_str)
                        .unwrap_or_default();
                    self.log(
                        log::Level::Debug,
                        &format!("Перерахунок адреси {source_id} #{id} не вдався: {e}"),
                    );
                }
                Err(e) => return Err(e),
            }
        }
        Ok(count)
    }

    /// `_still_polled(source_id, subscription_id)`.
    pub(crate) fn still_polled(
        &self,
        source_id: &str,
        subscription_id: i64,
    ) -> Result<bool, Error> {
        let current = match self.store(source_id)?.subscription(subscription_id) {
            Err(e) if e.class == "KeyError" => return Ok(false),
            other => other?,
        };
        Ok(flag(&current, "enabled")? && !flag(&current, "archived")?)
    }
}

fn lock_set(pending: &Pending) -> MutexGuard<'_, py_set::IntSet> {
    lock(pending)
}

fn stored(cell: &Cell) -> journal_codec_rs::port::api::Stored<'_> {
    use journal_codec_rs::port::api::Stored;
    match cell {
        Cell::Null => Stored::Null,
        Cell::Text(t) => Stored::Text(t),
        Cell::Blob(b) => Stored::Bytes(b),
        _ => Stored::Other,
    }
}
