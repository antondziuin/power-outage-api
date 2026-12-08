//! The Rust port of `db_lock.py`.
//!
//! The Rust API is [`api`] (GLOSSARY: `ObservedLock`, `LockSample`). Every export of the
//! original works on lock objects, `Path` objects, threads or the monotonic clock, which a
//! recorded case cannot carry, so all of them stay in Python (`rust-anything.json`). The one
//! top-level function, [`script`], is a harness export: it drives the API through a list of
//! steps, as its Python twin `record-env/db_lock_twin.py` drives the original.

#![forbid(unsafe_code)]

// The harness driver is test scaffolding, like tests/: it lives outside src/ so that src/ holds
// only the port (rust/notes/unit-playbook.md, section 5).
#[path = "../harness/script.rs"]
mod script;

/// Observe the shared SQLite connection lock only in the monitored IIS worker.
pub mod api {
    use std::path::{Component, Path, PathBuf};
    use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
    use std::time::Instant;

    /// A poisoned mutex still holds consistent data here: every critical section only assigns.
    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `time.monotonic()`, in seconds.
    pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;
    /// `threading.get_native_id()`.
    pub type NativeId = Arc<dyn Fn() -> u64 + Send + Sync>;

    /// Where an [`ObservedLock`] reads the time and the current thread.
    #[derive(Clone)]
    pub struct Probes {
        /// The monotonic clock.
        pub monotonic: Clock,
        /// The operating system's id of the calling thread.
        pub native_id: NativeId,
    }

    impl Default for Probes {
        fn default() -> Self {
            static START: OnceLock<Instant> = OnceLock::new();
            let start = *START.get_or_init(Instant::now);
            Self {
                monotonic: Arc::new(move || start.elapsed().as_secs_f64()),
                native_id: Arc::new(gettid::gettid),
            }
        }
    }

    /// Releasing a lock nobody holds (Python: `RuntimeError: release unlocked lock`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ReleaseUnlocked;

    impl std::fmt::Display for ReleaseUnlocked {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("RuntimeError: release unlocked lock")
        }
    }

    impl std::error::Error for ReleaseUnlocked {}

    /// `threading.Lock`: not owned by a thread, so any thread may release it.
    #[derive(Default)]
    pub struct PlainLock {
        locked: Mutex<Option<std::thread::ThreadId>>,
        freed: Condvar,
    }

    impl PlainLock {
        /// `acquire(blocking=False)`.
        pub fn try_acquire(&self) -> bool {
            let mut slot = lock(&self.locked);
            if slot.is_some() {
                return false;
            }
            *slot = Some(std::thread::current().id());
            true
        }

        /// `acquire()`.
        pub fn acquire(&self) {
            let mut locked = lock(&self.locked);
            while locked.is_some() {
                locked = self
                    .freed
                    .wait(locked)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            *locked = Some(std::thread::current().id());
        }

        /// `release()`.
        pub fn release(&self) -> Result<(), ReleaseUnlocked> {
            let mut locked = lock(&self.locked);
            if locked.is_none() {
                return Err(ReleaseUnlocked);
            }
            *locked = None;
            self.freed.notify_one();
            Ok(())
        }

        /// `locked()`.
        pub fn locked(&self) -> bool {
            lock(&self.locked).is_some()
        }

        /// Whether the calling thread is the current holder.
        pub fn is_held_by_current_thread(&self) -> bool {
            *lock(&self.locked) == Some(std::thread::current().id())
        }
    }

    /// One thread waiting for an [`ObservedLock`].
    #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
    pub struct WaiterSample {
        /// Its native thread id.
        pub thread: u64,
        /// How long it has waited, in milliseconds.
        pub wait_ms: i64,
    }

    /// `ObservedLock.sample()`: the original's dict, keys in its order.
    #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
    pub struct LockSample {
        /// The holder's native thread id.
        pub owner: Option<u64>,
        /// How long the holder has held the lock, in milliseconds (0 when free).
        pub held_ms: i64,
        /// How many threads wait.
        pub waiter_count: usize,
        /// The 32 longest waiters, longest first.
        pub waiters: Vec<WaiterSample>,
    }

    #[derive(Default)]
    struct Observations {
        owner: Option<(u64, f64)>,
        /// `_waiters`, a dict in insertion order.
        waiters: Vec<(u64, f64)>,
    }

    /// `round(1000 * seconds)`: Python rounds half to even.
    fn ms(seconds: f64) -> i64 {
        (1000.0 * seconds).round_ties_even() as i64
    }

    /// `ObservedLock` (`db_lock.py:10`): a lock that records its owner and its waiters.
    pub struct ObservedLock {
        lock: PlainLock,
        state: Mutex<Observations>,
        probes: Probes,
    }

    impl Default for ObservedLock {
        fn default() -> Self {
            Self::with_probes(Probes::default())
        }
    }

    impl ObservedLock {
        /// A lock that reads the time and thread ids through `probes`.
        pub fn with_probes(probes: Probes) -> Self {
            Self {
                lock: PlainLock::default(),
                state: Mutex::default(),
                probes,
            }
        }

        /// `__enter__`: take the lock, waiting as a recorded waiter while another thread has it.
        pub fn enter(&self) {
            let thread = (self.probes.native_id)();
            if !self.lock.try_acquire() {
                {
                    let mut state = lock(&self.state);
                    let now = (self.probes.monotonic)();
                    match state.waiters.iter_mut().find(|w| w.0 == thread) {
                        Some(waiter) => waiter.1 = now,
                        None => state.waiters.push((thread, now)),
                    }
                }
                self.lock.acquire();
                lock(&self.state).waiters.retain(|w| w.0 != thread);
            }
            lock(&self.state).owner = Some((thread, (self.probes.monotonic)()));
        }

        /// `__exit__`: forget the owner and release the lock.
        pub fn exit(&self) -> Result<(), ReleaseUnlocked> {
            let mut state = lock(&self.state);
            state.owner = None;
            self.lock.release()
        }

        /// Whether `thread` waits for the lock.
        pub fn is_waiting(&self, thread: u64) -> bool {
            lock(&self.state).waiters.iter().any(|w| w.0 == thread)
        }

        /// Whether the lock is held.
        pub fn locked(&self) -> bool {
            self.lock.locked()
        }

        /// `sample` (`db_lock.py:36`).
        pub fn sample(&self) -> LockSample {
            let state = lock(&self.state);
            let now = (self.probes.monotonic)();
            let mut waiters = state.waiters.clone();
            // Python's sorted() compares floats with `<`: stable, and -0.0 equals 0.0 (`+ 0.0`
            // turns -0.0 into 0.0). `total_cmp` is a total order, so the sort cannot panic; it
            // differs from `<` only on NaN, which the clock (`Instant`) never gives.
            waiters.sort_by(|a, b| (a.1 + 0.0).total_cmp(&(b.1 + 0.0)));
            LockSample {
                owner: state.owner.map(|(thread, _)| thread),
                held_ms: state.owner.map_or(0, |(_, since)| ms(now - since)),
                waiter_count: waiters.len(),
                waiters: waiters
                    .iter()
                    .take(32)
                    .map(|&(thread, started)| WaiterSample {
                        thread,
                        wait_ms: ms(now - started),
                    })
                    .collect(),
            }
        }
    }

    /// What `connection_lock` returns: a plain lock, or an observed one for the observed database.
    pub enum ConnectionLock {
        /// `threading.Lock()`.
        Plain(PlainLock),
        /// An [`ObservedLock`] that [`samples`] reports.
        Observed(Arc<ObservedLock>),
    }

    impl ConnectionLock {
        /// `__enter__`.
        pub fn enter(&self) {
            match self {
                Self::Plain(plain) => plain.acquire(),
                Self::Observed(observed) => observed.enter(),
            }
        }

        /// `__exit__`.
        pub fn exit(&self) -> Result<(), ReleaseUnlocked> {
            match self {
                Self::Plain(plain) => plain.release(),
                Self::Observed(observed) => observed.exit(),
            }
        }

        /// Whether the calling thread currently holds this lock (used by `db-rs` so re-entrant
        /// reads inside an open transaction stay on the writer connection while concurrent threads
        /// use the WAL reader pool).
        pub fn is_held_by_current_thread(&self) -> bool {
            match self {
                Self::Plain(plain) => plain.is_held_by_current_thread(),
                Self::Observed(observed) => observed.lock.is_held_by_current_thread(),
            }
        }
    }

    static OBSERVED_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);
    static LOCKS: Mutex<Vec<Weak<ObservedLock>>> = Mutex::new(Vec::new());

    /// `observe_database` (`db_lock.py:55`): observe the locks of this database from now on
    /// (`None`: of no database, the initial state).
    pub fn observe_database(path: Option<PathBuf>) {
        *lock(&OBSERVED_PATH) = path;
    }

    /// The database [`observe_database`] set last.
    pub fn observed_database() -> Option<PathBuf> {
        lock(&OBSERVED_PATH).clone()
    }

    /// `pathlib.Path.__eq__`: the same parts once `.` parts and separators are normalized;
    /// case-insensitive on Windows.
    pub fn same_path(a: &Path, b: &Path) -> bool {
        fn parts(path: &Path) -> Vec<String> {
            let parts = path.components().filter(|c| *c != Component::CurDir);
            parts
                .map(|c| {
                    let text = c.as_os_str().to_string_lossy();
                    if cfg!(windows) {
                        text.replace('/', "\\").to_lowercase()
                    } else {
                        text.into_owned()
                    }
                })
                .collect()
        }
        parts(a) == parts(b)
    }

    /// `connection_lock` (`db_lock.py:60`).
    pub fn connection_lock(path: &Path) -> ConnectionLock {
        connection_lock_with(path, Probes::default())
    }

    /// [`connection_lock`] whose observed lock reads the time and thread ids through `probes`.
    pub fn connection_lock_with(path: &Path, probes: Probes) -> ConnectionLock {
        let observed = lock(&OBSERVED_PATH)
            .as_deref()
            .is_some_and(|observed| same_path(path, observed));
        if !observed {
            return ConnectionLock::Plain(PlainLock::default());
        }
        let observed = Arc::new(ObservedLock::with_probes(probes));
        let mut locks = lock(&LOCKS);
        locks.retain(|weak| weak.strong_count() > 0);
        locks.push(Arc::downgrade(&observed));
        ConnectionLock::Observed(observed)
    }

    /// `samples` (`db_lock.py:69`): the four live observed locks with the most waiters, then
    /// the longest held.
    pub fn samples() -> Vec<LockSample> {
        let locks: Vec<_> = lock(&LOCKS).iter().filter_map(Weak::upgrade).collect();
        let mut observed: Vec<LockSample> = locks.iter().map(|l| l.sample()).collect();
        observed.sort_by_key(|s| std::cmp::Reverse((s.waiter_count, s.held_ms)));
        observed.truncate(4);
        observed
    }
}

/// Harness export: run `steps` against the API and return what each step observed
/// (`record-env/db_lock_twin.py` documents the steps).
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    script::run(steps)
}
