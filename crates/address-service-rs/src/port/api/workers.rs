//! The background workers: the poll loop, the cache backfill, the state feed maintenance, the
//! regional catalogue loops, and start and stop.

use super::*;
use db_rs::port::api::sqlite_error;

const OVERRIDES_TABLE_SQL: &str =
    "SELECT 1 FROM sqlite_master WHERE type='table' AND name='address_group_overrides'";
const OVERRIDES_SQL: &str = "SELECT source_id,settlement,street,building,
                group_code,updated_at FROM address_group_overrides ORDER BY source_id,settlement,street,building";

fn fnv(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash = (*hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
    }
}

impl AddressService {
    // The parent task owns all futures, so stop() cancels every region together.
    async fn poll_loop(self: Arc<Self>) {
        if !self.settings().poll_on_startup {
            (self.env.loop_sleep)(self.settings().address_poll_interval).await;
        }
        let sources = self.parent.sources();
        let workers = sources.keys().map(|id| self.region_loop(id));
        futures::future::join(futures::future::join_all(workers), self.poll_maintenance()).await;
    }

    async fn region_loop(&self, source_id: &str) {
        loop {
            let started = self.clock();
            let result = self.poll_region(source_id).await;
            let settings = self.settings();
            let mut wait = settings.address_poll_interval;
            if let Err(e) = result {
                if !e.is_exception() {
                    return;
                }
                self.log(
                    log::Level::Error,
                    &format!("[{source_id}] Не вдалося виконати адресне опитування"),
                );
            } else {
                // Keep regional changes flowing during long pauses. Wake at the
                // probe deadline even when a failed request took most of a pass.
                let pause = self.paused_for(source_id);
                if pause > 0.0 {
                    wait = wait.min(pause);
                } else if settings.address_refresh_interval > 0.0 {
                    wait = wait.min(
                        (settings.address_refresh_interval - (self.clock() - started)).max(1.0),
                    );
                }
            }
            (self.env.loop_sleep)(wait).await;
        }
    }

    async fn poll_maintenance(&self) {
        loop {
            let result = self
                .run_store_work(|svc| {
                    let settings = svc.settings();
                    svc.integration_store
                        .expire_states(settings.integration_state_max_age_seconds, 1000)?;
                    svc.integration_store
                        .prune_events(settings.integration_event_retention_days)?;
                    let mut enabled = Vec::new();
                    for (id, source) in svc.parent.sources() {
                        if source.enabled && svc.supported(&id)? {
                            enabled.push(id);
                        }
                    }
                    Ok(enabled)
                })
                .await;
            match result {
                Ok(enabled) => self.maintain_journal(&enabled).await,
                Err(e) if !e.is_exception() => return,
                Err(_) => self.log(log::Level::Error, "Не вдалося обслужити журнал адрес"),
            }
            (self.env.loop_sleep)(self.settings().address_poll_interval).await;
        }
    }

    fn spawn(&self, work: impl Future<Output = ()> + Send + 'static) -> Task {
        Task {
            id: self.next_task_id(),
            handle: spawn_task(work),
        }
    }

    /// `await start()`: the poll loop, the backfill, the feed worker, the regional catalogue
    /// loops and the sweeps.
    pub async fn start(&self) -> Result<(), Error> {
        let Some(me) = self.me() else {
            return Ok(());
        };
        let stop = self.st().stop_task.clone();
        if let Some(stop) = stop {
            let _ = stop.wait().await;
            self.st().stop_task = None;
        }
        self.st().stopping = false;
        if self.st().task.as_ref().is_none_or(Task::done) {
            let task = self.spawn(Arc::clone(&me).poll_loop());
            self.st().task = Some(task);
        }
        if self.st().backfill_task.as_ref().is_none_or(Task::done) {
            self.st().backfill_pending = true;
            let task = self.spawn(Arc::clone(&me).backfill());
            self.st().backfill_task = Some(task);
        }
        if self.st().feed_task.as_ref().is_none_or(Task::done) {
            let task = self.spawn(Arc::clone(&me).maintain_feed());
            self.st().feed_task = Some(task);
        }
        if self.settings().regional_catalog_interval > 0.0 {
            for source_id in self.parent.sources().keys() {
                let idle = self
                    .st()
                    .catalog_tasks
                    .get(source_id)
                    .is_none_or(Task::done);
                if self.regional(source_id)? && idle {
                    let task = self.spawn(Arc::clone(&me).catalog_loop(source_id.clone()));
                    self.st().catalog_tasks.insert(source_id.clone(), task);
                }
            }
        }
        self.sweeps().launch().await
    }

    /// `_backfill()`: project every saved street from the cache, in pages.
    async fn backfill(self: Arc<Self>) {
        struct Done<'a>(&'a AddressService);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.st().backfill_pending = false;
            }
        }
        let done = Done(&self);
        let built = self.backfill_pages().await;
        drop(done);
        let snapshots = match built {
            Ok(snapshots) => snapshots,
            Err(e) if !e.is_exception() => return,
            Err(_) => {
                self.log(
                    log::Level::Error,
                    "Не вдалося побудувати інтеграційні проекції з кешу вулиць",
                );
                IndexMap::new()
            }
        };
        for source_id in self.parent.sources().keys() {
            if !self.supported(source_id).unwrap_or(false) {
                continue;
            }
            let changed = match snapshots.get(source_id) {
                None => true,
                Some(before) => {
                    let Ok(database) = self.parent.database(source_id) else {
                        return;
                    };
                    match self
                        .run_store_work(move |_| Ok(database.latest_snapshot_id()?))
                        .await
                    {
                        Ok(now) => now != *before,
                        Err(_) => return,
                    }
                }
            };
            if changed {
                self.start_reprojection(source_id);
            }
        }
    }

    async fn backfill_pages(&self) -> Result<IndexMap<String, Option<i64>>, Error> {
        let snapshots = self
            .run_store_work(|service| {
                let mut out = IndexMap::new();
                for source_id in service.parent.sources().keys() {
                    if service.supported(source_id)? {
                        let id = service.parent.database(source_id)?.latest_snapshot_id()?;
                        out.insert(source_id.clone(), id);
                    }
                }
                Ok(out)
            })
            .await?;
        let mut last = [String::new(), String::new(), String::new()];
        loop {
            let after = last.clone();
            let rows = self
                .run_store_work(move |service| {
                    let keys = [after[0].as_str(), after[1].as_str(), after[2].as_str()];
                    service.streets_page(None, &keys)
                })
                .await?;
            if rows.is_empty() {
                break;
            }
            for row in rows {
                last = [row[0].clone(), row[1].clone(), row[2].clone()];
                let [source_id, settlement, street] = &last;
                let known = self.parent.sources().contains_key(source_id);
                if !known || !self.supported(source_id)? {
                    continue;
                }
                let lock = self.source_lock(source_id)?;
                let guard = lock.lock().await;
                let (sid, set, st) = (source_id.clone(), settlement.clone(), street.clone());
                self.run_store_work(move |service| service.project_cached_street(&sid, &set, &st))
                    .await?;
                drop(guard);
                (self.env.loop_sleep)(0.0).await;
            }
        }
        Ok(snapshots)
    }

    /// `_maintain_feed()`: one maintenance pass a minute, earlier after a new regional snapshot.
    async fn maintain_feed(self: Arc<Self>) {
        let mut initial = true;
        let mut wakeup = self.feed_wakeup.subscribe();
        while !self.stopping() {
            match self.maintain_feed_once(initial).await {
                Ok(()) => initial = false,
                Err(e) if !e.is_exception() => return,
                Err(_) => self.log(
                    log::Level::Error,
                    "Не вдалося обслужити стрічку станів інтеграцій",
                ),
            }
            let limit = std::time::Duration::from_secs_f64(FEED_MAINTENANCE_INTERVAL);
            let _ = tokio::time::timeout(limit, wakeup.wait_for(|set| *set)).await;
            self.feed_wakeup.send_replace(false);
        }
    }

    /// `await maintain_feed_once(initial=...)`: number untracked rows, refresh references after
    /// a new regional snapshot, a Kyiv date change, changed manual queues or an hour, and mark
    /// the feed ready after the first complete pass.
    pub async fn maintain_feed_once(&self, initial: bool) -> Result<(), Error> {
        /// The `finally` of the pass: the high water is written also when it is cancelled.
        struct HighWater<'a>(&'a AddressService);
        impl Drop for HighWater<'_> {
            fn drop(&mut self) {
                self.0.write_feed_high_water();
            }
        }
        let _high_water = HighWater(self);
        self.feed_pass(initial).await
    }

    async fn feed_pass(&self, initial: bool) -> Result<(), Error> {
        let store = Arc::clone(&self.integration_store);
        loop {
            let store_copy = Arc::clone(&store);
            let perf = Arc::clone(&self.env.perf_counter);
            let repaired = self
                .run_store_work(move |_| {
                    let mut clock = || (perf)();
                    Ok(store_copy.repair_untracked(
                        None,
                        integration_db_rs::port::api::REPAIR_BUDGET,
                        50,
                        &mut clock,
                    )?)
                })
                .await?;
            if repaired == 0 {
                break;
            }
            (self.env.loop_sleep)(FEED_REPAIR_PAUSE).await;
        }
        let day = self
            .now()
            .to_zoned(scraper_rs::port::api::source_tz().clone())
            .date();
        let overrides = self
            .run_store_work(|service| service.override_digest())
            .await?;
        let full = {
            let st = self.st();
            initial
                || st.last_full_reference_refresh.is_none()
                || st.feed_day != Some(day)
                || st.feed_overrides != Some(overrides)
                || st
                    .last_full_reference_refresh
                    .is_some_and(|at| (self.env.monotonic)() - at >= FEED_REFERENCE_INTERVAL)
        };
        let due = {
            let mut st = self.st();
            (full || !st.reference_sources.is_empty())
                .then(|| std::mem::take(&mut st.reference_sources))
        };
        if let Some(due) = due {
            let names: Vec<String> = match full {
                true => self.parent.sources().keys().cloned().collect(),
                false => due.iter().cloned().collect(),
            };
            let mut sources = Vec::new();
            for source_id in names {
                if self.supported(&source_id)? {
                    sources.push(source_id);
                }
            }
            struct Restore<'a>(&'a AddressService, Option<BTreeSet<String>>, bool);
            impl Drop for Restore<'_> {
                fn drop(&mut self) {
                    if let Some(due) = self.1.take() {
                        let mut st = self.0.st();
                        st.reference_sources.extend(due);
                        if self.2 {
                            st.last_full_reference_refresh = None;
                        }
                    }
                }
            }
            let mut restore = Restore(self, Some(due), full);
            let store_copy = Arc::clone(&store);
            let perf = Arc::clone(&self.env.perf_counter);
            self.run_store_work(move |_| {
                let mut clock = || (perf)();
                let budget = integration_db_rs::port::api::REPAIR_BUDGET;
                Ok(store_copy.refresh_references(&sources, None, 50, budget, &mut clock)?)
            })
            .await?;
            restore.1 = None;
            if full {
                self.st().last_full_reference_refresh = Some((self.env.monotonic)());
            }
        }
        {
            let mut st = self.st();
            st.feed_day = Some(day);
            st.feed_overrides = Some(overrides);
        }
        if initial {
            let store_copy = Arc::clone(&store);
            self.run_store_work(move |_| Ok(store_copy.set_references_materialized()?))
                .await?;
        }
        Ok(())
    }

    /// `_override_digest()`: the manual queues' rows (another process sets them), as a hash.
    fn override_digest(&self) -> Result<Option<u64>, Error> {
        Ok(self.parent.db.read(|conn| {
            let mut table = conn.prepare(OVERRIDES_TABLE_SQL).map_err(sqlite_error)?;
            if table
                .query([])
                .map_err(sqlite_error)?
                .next()
                .map_err(sqlite_error)?
                .is_none()
            {
                return Ok(None);
            }
            let mut statement = conn.prepare(OVERRIDES_SQL).map_err(sqlite_error)?;
            let mut rows = statement.query([]).map_err(sqlite_error)?;
            let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
            while let Some(row) = rows.next().map_err(sqlite_error)? {
                for i in 0..6 {
                    let cell = row
                        .get::<_, rusqlite::types::Value>(i)
                        .map_err(sqlite_error)?;
                    fnv(&mut hash, format!("{cell:?}").as_bytes());
                    fnv(&mut hash, &[0]);
                }
                fnv(&mut hash, &[1]);
            }
            Ok(Some(hash))
        })?)
    }

    /// `_write_feed_high_water()`: an `OSError` is logged.
    fn write_feed_high_water(&self) {
        if let Err(e) = self.integration_store.write_feed_high_water()
            && is_a(e.class, "OSError")
        {
            self.log(
                log::Level::Warn,
                "Не вдалося записати high water стрічки станів інтеграцій",
            );
        }
    }

    /// `await stop()`: stop every worker, write the last high water, close the clients.
    pub async fn stop(&self) -> Result<(), Error> {
        let Some(me) = self.me() else {
            return Ok(());
        };
        let stop = {
            let mut st = self.st();
            st.stopping = true;
            st.stop_task.clone()
        };
        let stop = match stop {
            Some(stop) => stop,
            None => self.spawn_shared(
                async move {
                    me.stop_owned_work().await;
                    Ok(())
                },
                |service, task| service.st().stop_task = Some(task),
            ),
        };
        stop.wait().await
    }

    async fn stop_owned_work(&self) {
        self.sweeps().shutdown().await;
        let (tasks, shared_runs, shared_found) = {
            let mut st = self.st();
            let mut tasks: Vec<Task> = st.manual_workers.drain().map(|(_, t)| t).collect();
            tasks.extend(st.reprojections.drain().map(|(_, t)| t));
            tasks.extend(st.catalog_tasks.drain().map(|(_, t)| t));
            let runs: Vec<Shared<i64>> = st.catalog_runs.drain().map(|(_, t)| t).collect();
            let found: Vec<Shared<Vec<String>>> = st.discovering.drain().map(|(_, t)| t).collect();
            st.reprojection_requests.clear();
            st.manual_pending.clear();
            st.manual_queues.clear();
            (tasks, runs, found)
        };
        for task in &tasks {
            task.handle.abort();
        }
        for run in &shared_runs {
            run.abort.abort();
        }
        for found in &shared_found {
            found.abort.abort();
        }
        for task in tasks {
            let _ = task.handle.await;
        }
        for run in shared_runs {
            let _ = run.wait().await;
        }
        for found in shared_found {
            let _ = found.wait().await;
        }
        self.st().discovery_records.clear();
        let backfill = self.st().backfill_task.take();
        if let Some(task) = backfill {
            task.handle.abort();
            let _ = task.handle.await;
        }
        let feed = self.st().feed_task.take();
        if let Some(task) = feed {
            task.handle.abort();
            let _ = task.handle.await;
            self.write_feed_high_water();
        }
        let poll = self.st().task.take();
        if let Some(task) = poll {
            task.handle.abort();
            let _ = task.handle.await;
        }
        let clients: Vec<Arc<dyn AddressClient>> = self.st().clients.values().cloned().collect();
        let closing = clients.iter().map(|client| client.aclose());
        let _ = futures::future::join_all(closing).await;
    }

    /// `_catalog_loop(source_id)`: collect a regional catalogue when it is missing or older
    /// than `regional_catalog_interval`.
    async fn catalog_loop(self: Arc<Self>, source_id: String) {
        let interval = self.settings().regional_catalog_interval;
        let mut failures: i32 = 0;
        (self.env.loop_sleep)(CATALOG_STARTUP_DELAY).await;
        while !self.stopping() {
            let sid = source_id.clone();
            let wait = match self
                .run_store_work(move |service| service.catalog_due_in(&sid))
                .await
            {
                Ok(wait) => wait,
                Err(e) if !e.is_exception() => return,
                Err(_) => {
                    self.log(
                        log::Level::Error,
                        &format!("[{source_id}] Не вдалося перевірити вік довідника адрес"),
                    );
                    CATALOG_RETRY
                }
            };
            if wait > 0.0 {
                (self.env.loop_sleep)(wait).await;
                continue;
            }
            match self.parent.source(&source_id) {
                Ok(source) if source.enabled => {}
                Ok(_) => {
                    (self.env.loop_sleep)(interval).await;
                    continue;
                }
                Err(_) => return,
            }
            match self.collect_catalog(&source_id).await {
                Ok(_) => failures = 0,
                Err(e) if !e.is_exception() => return,
                Err(_) => {
                    failures += 1;
                    let delay = interval.min(CATALOG_RETRY * 2f64.powi((failures - 1).min(5)));
                    self.log(
                        log::Level::Info,
                        &format!(
                            "[{source_id}] Наступна спроба зібрати довідник адрес через {} с",
                            fetchers_rs::port::api::format_0f(delay)
                        ),
                    );
                    (self.env.loop_sleep)(delay).await;
                }
            }
        }
    }
}
