//! The pool the library crates run their blocking work on (`asyncio.to_thread` /
//! `run_in_threadpool` of the original: SQLite reads and writes, certificate files, profile
//! folders), injectable so that rust/app's core mode can track every such task for its clean
//! stop (rust/notes/p5-routes-plan.md section 3.8, slice C1).
//!
//! A crate keeps a [`BlockingPool`] in its Env or Options. The default is
//! [`BlockingPool::plain`]: `tokio::task::spawn_blocking`, exactly what the crates called before,
//! so existing callers, tests and recordings are unchanged. rust/app's core mode passes
//! `core_runtime::blocking::Blocking::pool()`, whose jobs `Blocking::close_and_wait` waits for
//! before `Runtime::shutdown_background`.
//!
//! The pool is type-erased (one value serves every crate and every result type): a job is a
//! boxed `FnOnce()`, and [`BlockingPool::run`] carries the result back through a oneshot channel.
//! A panic of the work, or a job cancelled before it started because the runtime shut down, is
//! the same `JoinError` that `spawn_blocking(work).await` gives.

use std::fmt;
use std::sync::Arc;

use tokio::sync::oneshot;
use tokio::task::{JoinError, JoinHandle};

/// One piece of blocking work as the pool receives it.
pub type Job = Box<dyn FnOnce() + Send + 'static>;

/// Where blocking work runs. Clones share the spawner.
///
/// The spawner's contract is `tokio::task::spawn_blocking`'s: it runs the job once on a thread
/// that may block, and the handle ends when the job has returned (or panicked).
#[derive(Clone)]
pub struct BlockingPool(Arc<dyn Fn(Job) -> JoinHandle<()> + Send + Sync>);

impl BlockingPool {
    /// A pool over `spawn` (rust/app: `move |job| blocking.spawn(job)` of its tracked pool).
    pub fn new(spawn: impl Fn(Job) -> JoinHandle<()> + Send + Sync + 'static) -> Self {
        BlockingPool(Arc::new(spawn))
    }

    /// `tokio::task::spawn_blocking`, untracked: what every crate used before the pool existed.
    pub fn plain() -> Self {
        BlockingPool::new(tokio::task::spawn_blocking)
    }

    /// Hands `job` to the pool, as `tokio::task::spawn_blocking(job)` does.
    pub fn spawn(&self, job: Job) -> JoinHandle<()> {
        (self.0)(job)
    }

    /// `spawn_blocking(work).await`: runs `work` on the pool and waits for its result. Dropping
    /// the future does not stop the work, which runs to its end on its thread.
    pub async fn run<T, F>(&self, work: F) -> Result<T, JoinError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let (send, mut receive) = oneshot::channel();
        self.spawn(Box::new(move || {
            // Nobody listens any more when the caller's future was dropped.
            let _ = send.send(work());
        }))
        .await?;
        // INFALLIBLE: the handle ended without a JoinError, so the job ran to its end, and its
        // last step sent the value (the spawner's contract above).
        Ok(receive
            .try_recv()
            .expect("a pool's job returned without running its work"))
    }
}

impl Default for BlockingPool {
    /// [`BlockingPool::plain`].
    fn default() -> Self {
        BlockingPool::plain()
    }
}

impl fmt::Debug for BlockingPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BlockingPool")
    }
}
