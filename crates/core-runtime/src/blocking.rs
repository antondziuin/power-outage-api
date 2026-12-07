//! Blocking work (SQLite, compression, file reads) on tokio's blocking pool, every task tracked
//! so the clean stop (routes plan section 3.8) can wait for all of them before
//! `Runtime::shutdown_background`, which would leave a running task's thread behind (a SQLite
//! write cut off at exit, a `.feed-hw` never written).
//!
//! The original runs such work through `asyncio.to_thread` / `run_in_threadpool` on worker
//! threads that the interpreter joins before the process exits, so a started job finishes.
//! [`Blocking::close_and_wait`] is that join.

use std::time::Duration;

use tokio::task::{JoinError, JoinHandle};
use tokio_util::task::TaskTracker;

/// The tracked blocking pool of one application. Clones share the tracking.
#[derive(Clone, Default, Debug)]
pub struct Blocking {
    tracker: TaskTracker,
}

impl Blocking {
    pub fn new() -> Self {
        Self::default()
    }

    /// `tokio::task::spawn_blocking(task)`, tracked. Also after [`Self::close_and_wait`] has
    /// started (a stop step may still need SQLite): such a task is waited for too.
    pub fn spawn<F, T>(&self, task: F) -> JoinHandle<T>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.tracker.spawn_blocking(task)
    }

    /// `await asyncio.to_thread(task)`: runs `task` on the pool and waits for its result. A
    /// panic of the task is the `JoinError`. Dropping the future does not stop the task, which
    /// stays tracked until it returns.
    pub async fn run<F, T>(&self, task: F) -> Result<T, JoinError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.spawn(task).await
    }

    /// This pool as the library crates take it (`blocking_pool::BlockingPool` in their Env or
    /// Options): every job they start is tracked here, so [`Self::close_and_wait`] waits for it.
    pub fn pool(&self) -> blocking_pool::BlockingPool {
        let pool = self.clone();
        blocking_pool::BlockingPool::new(move |job| pool.spawn(job))
    }

    /// Tasks started and not finished yet.
    pub fn len(&self) -> usize {
        self.tracker.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tracker.is_empty()
    }

    /// Whether [`Self::close_and_wait`] was called.
    pub fn is_closed(&self) -> bool {
        self.tracker.is_closed()
    }

    /// The last step of the clean stop: waits until every task has returned, at most `limit`
    /// (`None`: no limit). `false` when the limit passed first. Called after the drain and the
    /// stop chain, before `shutdown_background`.
    pub async fn close_and_wait(&self, limit: Option<Duration>) -> bool {
        self.tracker.close();
        match limit {
            Some(limit) => tokio::time::timeout(limit, self.tracker.wait())
                .await
                .is_ok(),
            None => {
                self.tracker.wait().await;
                true
            }
        }
    }
}
