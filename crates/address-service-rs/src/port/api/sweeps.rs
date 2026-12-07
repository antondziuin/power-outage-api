//! The catalogue sweeps the service owns (`self.sweep = StreetSweep(self)`,
//! `self.group_sweep = KyivGroupSweep(self)`): street-sweep-rs's [`StreetSweep`] and
//! kyiv-group-sweep-rs's [`KyivGroupSweep`] with this service as their manager. Both read the
//! service through a weak reference, so the service owns them (no reference cycle).

use super::*;
use kyiv_group_sweep_rs::port::api::{self as kgs, GroupLookup, GroupSweepManager, KyivGroupSweep};
use py_datetime::Naive;
use std::sync::OnceLock;
use street_sweep_rs::port::api::{self as ss, StreetSweep, SweepManager, text_of};

pub type Street<L> = StreetSweep<StreetLink<L>>;
pub type Group<L> = KyivGroupSweep<GroupLink<L>>;

fn py(e: Error) -> PyError {
    PyError::new(e.class, e.message)
}

/// The service as a sweep's manager reads it: weak, so the service owns its sweeps.
pub struct Svc(Weak<AddressService>);

impl Svc {
    /// The service (`CancelledError` once it is gone).
    fn get(&self) -> Result<Arc<AddressService>, PyError> {
        self.0
            .upgrade()
            .ok_or_else(|| PyError::new("CancelledError", ""))
    }

    /// `f(service)`, or `default` once the service is gone.
    fn on<R>(&self, default: R, f: impl FnOnce(&AddressService) -> R) -> R {
        self.0.upgrade().map_or(default, |s| f(&s))
    }
}

/// `manager` of the street sweep.
pub struct StreetLink<L: GroupLookup + 'static> {
    svc: Svc,
    group: OnceLock<Weak<Group<L>>>,
}

impl<L: GroupLookup + 'static> StreetLink<L> {
    fn group(&self) -> Option<Arc<Group<L>>> {
        self.group.get().and_then(Weak::upgrade)
    }
}

impl<L: GroupLookup + 'static> SweepManager for StreetLink<L> {
    fn sources(&self) -> Vec<ss::SweepSource> {
        let all = self.svc.on(IndexMap::new(), |s| s.parent.sources());
        let to = |x: Source| ss::SweepSource {
            id: x.id,
            name: x.name,
            region: x.region,
            enabled: x.enabled,
            adapter: x.adapter,
        };
        all.into_values().map(to).collect()
    }

    fn settings(&self) -> ss::SweepSettings {
        self.svc.on(ss::SweepSettings::default(), |s| {
            let c = s.settings();
            ss::SweepSettings {
                address_min_delay: Some(c.address_min_delay),
                street_sweep_min_delay: Some(c.street_sweep_min_delay),
                street_sweep_default_delay: Some(c.street_sweep_default_delay),
                street_sweep_enabled: Some(c.street_sweep_enabled),
                street_sweep_startup_delay: Some(c.street_sweep_startup_delay),
                poll_timeout: Some(c.poll_timeout),
            }
        })
    }

    fn supported(&self, id: &str) -> bool {
        self.svc.on(false, |s| s.supported(id).unwrap_or(false))
    }

    fn unsupported_reason(&self, id: &str) -> Option<String> {
        self.svc
            .on(None, |s| s.unsupported_reason(id).ok().flatten())
    }

    fn regional(&self, id: &str) -> bool {
        self.svc.on(false, |s| s.regional(id).unwrap_or(false))
    }

    fn request_catalog(&self, id: &str) -> Result<(), PyError> {
        self.svc.get()?.request_catalog(id).map_err(py)
    }

    fn catalog_collection(&self, id: &str) -> Option<PyValue> {
        let found = self
            .svc
            .on(None, |s| s.catalog_collection(id).ok().flatten());
        found.map(PyValue::Dict)
    }

    fn stopping(&self) -> bool {
        self.svc.on(true, AddressService::stopping)
    }

    fn using_proxy(&self, id: &str) -> bool {
        self.svc
            .on(false, |s| s.client_of(id).is_some_and(|c| c.using_proxy()))
    }

    fn provider_pause(&self, id: &str) -> ss::ProviderPause {
        let d = self
            .svc
            .on(Dict::new(), |s| s.provider_pause(id).unwrap_or_default());
        ss::ProviderPause::from_dict(&d)
    }

    fn paused_for(&self, id: &str) -> f64 {
        self.svc.on(0.0, |s| s.paused_for(id))
    }

    fn catalog_membership(&self, id: &str) -> Result<Option<ss::Membership>, PyError> {
        let found = self.svc.get()?.catalog_membership(id).map_err(py)?;
        Ok(found.map(|m| ss::Membership {
            revision: Some(m.revision),
            keys: m.keys.as_ref().map(|k| k.iter().cloned().collect()),
        }))
    }

    fn active_street(&self, id: &str, settlement: &str, street: &str) -> bool {
        let key = (id.to_string(), settlement.to_string(), street.to_string());
        self.svc
            .on(false, |s| s.st().active_streets.contains_key(&key))
    }

    fn backfill_pending(&self) -> bool {
        self.svc.on(false, AddressService::backfill_pending)
    }

    fn monotonic(&self) -> f64 {
        self.svc.on(0.0, AddressService::clock)
    }

    fn sleep(&self, seconds: f64) -> ss::SleepFuture {
        self.svc.on(Box::pin(async {}), |s| (s.env.sleep)(seconds))
    }

    async fn sweep_street<'a>(
        &'a self,
        r: ss::StreetRequest<'a>,
    ) -> Result<ss::StreetResult, PyError> {
        let service = self.svc.get()?;
        let eligible = || (r.eligible)().map_err(Error::from);
        let request = SweepRequest {
            source_id: r.source_id,
            settlement: r.settlement,
            street: r.street,
            allow_proxy: r.allow_proxy,
            eligible: Some(&eligible),
            reset_proxy_session: r.reset_proxy_session,
        };
        // `provider_request_purpose.set("sweep")` around the call (logs-rs reads it).
        let swept = Box::pin(service.sweep_street(request));
        let found = logs_rs::port::api::Purpose(Some(r.purpose), swept).await;
        Ok(ss::StreetResult::from_dict(&found.map_err(py)?))
    }

    fn group_capture_controls(&self) {
        if let Some(group) = self.group() {
            let _ = group.capture_controls();
        }
    }

    fn group_controls_mode(&self, mode: &str) -> bool {
        self.group()
            .is_some_and(|g| g.controls_mode(mode).unwrap_or(false))
    }

    fn group_status(&self) -> PyValue {
        let status = self.group().and_then(|g| g.status().ok());
        status.unwrap_or(PyValue::Null)
    }

    async fn group_wake(&self) {
        if let Some(group) = self.group() {
            let _ = group.wake_async().await;
        }
    }

    async fn group_launch(&self) {
        if let Some(group) = self.group() {
            let _ = group.launch().await;
        }
    }

    async fn group_shutdown(&self) {
        if let Some(group) = self.group() {
            group.shutdown().await;
        }
    }
}

/// `manager` of the Kyiv group sweep: the service, its street sweep and the Kyiv group lookup.
pub struct GroupLink<L: GroupLookup + 'static> {
    svc: Svc,
    street: Arc<Street<L>>,
    lookup: Arc<L>,
    /// The street sweep's jobs as the last `jobs()` read them (`_params` needs the whole job).
    jobs: Mutex<IndexMap<String, ss::Job>>,
}

impl<L: GroupLookup + 'static> GroupLink<L> {
    fn store(&self) -> Result<Arc<AddressStore>, PyError> {
        self.svc.get()?.store(kgs::SOURCE).map_err(py)
    }
}

fn sweep_job(job: &ss::Job) -> kgs::SweepJob {
    let last_pass = job.last_pass.as_ref().map(|last| match last {
        PyValue::Dict(d) => text_of(d, "started_at"),
        _ => None,
    });
    kgs::SweepJob {
        mode: job.mode.clone(),
        state: job.state.clone(),
        paused_reason: job.paused_reason.clone(),
        generation: job.generation,
        pass_started_at: job.pass_started_at.clone(),
        last_pass,
        next_pass_at: job.next_pass_at.clone(),
    }
}

impl<L: GroupLookup + 'static> GroupSweepManager for GroupLink<L> {
    type Lookup = L;

    fn source(&self) -> Option<kgs::KyivSource> {
        let found = self
            .svc
            .on(None, |s| s.parent.sources().shift_remove(kgs::SOURCE));
        found.map(|x| kgs::KyivSource {
            enabled: x.enabled,
            adapter: x.adapter,
        })
    }

    fn settings(&self) -> kgs::GroupSweepSettings {
        let c = self.svc.on(None, |s| Some(s.settings()));
        kgs::GroupSweepSettings {
            group_lookup_enabled: c.as_ref().is_none_or(|c| c.group_lookup_enabled),
            street_sweep_startup_delay: c.map_or(0.0, |c| c.street_sweep_startup_delay),
        }
    }

    fn stopping(&self) -> bool {
        self.svc.on(true, AddressService::stopping)
    }

    fn backfill_pending(&self) -> bool {
        self.svc.on(false, AddressService::backfill_pending)
    }

    fn sweep_enabled(&self) -> bool {
        self.street.enabled()
    }

    fn jobs(&self) -> Result<IndexMap<String, kgs::SweepJob>, PyError> {
        let jobs = self.street.store.jobs(kgs::SOURCE)?;
        let found = jobs
            .iter()
            .map(|(m, j)| (m.clone(), sweep_job(j)))
            .collect();
        *lock(&self.jobs) = jobs;
        Ok(found)
    }

    fn params(&self, job: &kgs::SweepJob, now: Naive) -> Result<kgs::SweepContext, PyError> {
        let read = lock(&self.jobs).get(&job.mode).cloned();
        let read = read.ok_or_else(|| PyError::new("KeyError", py_text::repr(&job.mode)))?;
        let whole = ss::Job {
            pass_started_at: job.pass_started_at.clone(),
            ..read
        };
        let now = ss::Moment {
            local: now,
            offset: Some(0),
        };
        let params = Street::<L>::params(kgs::SOURCE, &whole, now)?;
        Ok(kgs::SweepContext {
            mode: job.mode.clone(),
            generation: job.generation,
            pass: job.pass_started_at.clone(),
            receipt_after: text_of(&params, "receipt_after").unwrap_or_default(),
        })
    }

    fn proxy_task(&self) -> Result<Option<kgs::ProxyTask>, PyError> {
        Ok(self.street.proxy_task()?.map(|t| kgs::ProxyTask {
            mode: t.mode,
            generation: t.generation,
            pass_started_at: t.pass_started_at,
            settlement: t.settlement,
            street: t.street,
            token: Some(t.token),
        }))
    }

    fn coordination(&self) -> &street_sweep_coordination_rs::port::api::StreetSweepCoordination {
        &self.street.coordination
    }

    fn catalog_membership(&self) -> Result<Option<kgs::Membership>, PyError> {
        let service = self.svc.get()?;
        let found = service.catalog_membership(kgs::SOURCE).map_err(py)?;
        Ok(found.map(|m| kgs::Membership {
            keys: m.keys.clone(),
        }))
    }

    fn street_covered(&self, settlement: &str, street: &str) -> Result<bool, PyError> {
        let service = self.svc.get()?;
        service
            .street_covered(kgs::SOURCE, settlement, street)
            .map_err(py)
    }

    fn cached_building_keys(&self, settlement: &str, street: &str) -> Result<Vec<String>, PyError> {
        self.store()?.cached_building_keys(settlement, street)
    }

    fn building_responses(&self, settlement: &str, street: &str) -> Result<kgs::Dict, PyError> {
        let found = self.store()?.building_responses(settlement, street)?;
        Ok(found
            .into_iter()
            .map(|(k, v)| (k, PyValue::Dict(v)))
            .collect())
    }

    fn street_checked_at(&self, settlement: &str, street: &str) -> Result<Option<String>, PyError> {
        let found = self.store()?.street_checked_at(settlement, street)?;
        Ok(found.and_then(|v| v.into_str().ok()))
    }

    fn materialize_reference(&self, key: &kgs::Key) -> Result<(), PyError> {
        let service = self.svc.get()?;
        service
            .integration_store
            .materialize_reference(key, true, None)
            .map(drop)
    }

    fn group_lookup(&self) -> &L {
        &self.lookup
    }

    fn monotonic(&self) -> f64 {
        self.svc.on(0.0, AddressService::clock)
    }

    fn sleep(&self, seconds: f64) -> kgs::SleepFuture {
        self.svc.on(Box::pin(async {}), |s| (s.env.sleep)(seconds))
    }

    fn run_store_work<'a, R: Send + 'static>(
        &'a self,
        _work: kgs::StoreWork,
        f: Box<dyn FnOnce() -> R + Send + 'static>,
    ) -> kgs::Boxed<'a, Result<R, PyError>> {
        Box::pin(async move {
            let service = self.svc.get()?;
            service.run_store_work(move |_| Ok(f())).await.map_err(py)
        })
    }
}

/// The two sweeps of the service; `launch` and `shutdown` are the street sweep's (it launches
/// and stops the Kyiv group sweep itself).
pub struct ServiceSweeps<L: GroupLookup + 'static> {
    pub street: Arc<Street<L>>,
    pub group: Arc<Group<L>>,
}

impl<L: GroupLookup + 'static> Sweeps for ServiceSweeps<L> {
    fn launch(&self) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move { Ok(self.street.launch().await?) })
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.street.shutdown())
    }
}

impl AddressService {
    /// `self.sweep = StreetSweep(self)` and `self.group_sweep = KyivGroupSweep(self)` over the
    /// Kyiv group `lookup` (the service's `group_lookup`): creates their tables, as the original's
    /// constructor does after the stores and the lookup, and makes them the service's sweeps.
    pub fn attach_sweeps<L: GroupLookup + 'static>(
        self: &Arc<Self>,
        lookup: Arc<L>,
        street: ss::Options,
        group: kgs::Options,
    ) -> Result<Arc<ServiceSweeps<L>>, Error> {
        let (service, db) = (Arc::downgrade(self), &self.parent.db);
        let link = Arc::new(StreetLink {
            svc: Svc(service.clone()),
            group: OnceLock::new(),
        });
        let street = StreetSweep::new(Arc::clone(&link), Arc::clone(db), street)?;
        let jobs = Mutex::new(IndexMap::new());
        let street_ref = Arc::clone(&street);
        let manager = GroupLink {
            svc: Svc(service),
            street: street_ref,
            lookup,
            jobs,
        };
        let group = KyivGroupSweep::new(Arc::new(manager), Arc::clone(db), group)?;
        let _ = link.group.set(Arc::downgrade(&group));
        let sweeps = Arc::new(ServiceSweeps { street, group });
        self.set_sweeps(Arc::clone(&sweeps) as Arc<dyn Sweeps>);
        Ok(sweeps)
    }
}
