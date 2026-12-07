//! The Rust port of `change_signal.py`.
//!
//! The Rust API is [`api`] (GLOSSARY: `ChangeSignal`). The original's only export, the class
//! `ChangeSignal`, stays in Python (`rust-anything.json`). The one top-level function, [`script`],
//! is a harness export: it drives the API through a list of steps inside a tokio runtime, as its
//! Python twin `record-env/change_signal_twin.py` drives the original inside an asyncio loop.

#![forbid(unsafe_code)]

// The harness driver is test scaffolding, like tests/: it lives outside src/ so that src/ holds
// only the port (rust/notes/unit-playbook.md, section 5).
#[path = "../harness/script.rs"]
mod script;

/// Wake local long polls after a committed journal write. SQLite remains authoritative.
pub mod api {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Mutex, MutexGuard, PoisonError};
    use tokio::sync::watch;

    /// `listen()` outside a running event loop (Python: `RuntimeError: no running event loop`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct NoRunningLoop;

    impl std::fmt::Display for NoRunningLoop {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("RuntimeError: no running event loop")
        }
    }

    impl std::error::Error for NoRunningLoop {}

    /// `asyncio.Event`: once set, it stays set.
    #[derive(Clone)]
    pub struct Event(watch::Receiver<bool>);

    impl Event {
        /// `is_set()`.
        pub fn is_set(&self) -> bool {
            *self.0.borrow()
        }

        /// `await wait()`: returns once the event is set, and never for an event that can no
        /// longer be set (its listener left before a commit).
        pub async fn wait(&mut self) {
            if self.0.wait_for(|set| *set).await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    /// `ChangeSignal` (`change_signal.py:7`): one per database connection, shared by its scoped
    /// views. `committed()` wakes every listener registered at that moment, once.
    #[derive(Default)]
    pub struct ChangeSignal {
        /// Set by writes that clients wait for; read and reset under the connection lock.
        pub pending: AtomicBool,
        next: AtomicU64,
        listeners: Mutex<BTreeMap<u64, watch::Sender<bool>>>,
    }

    /// A registration made by [`ChangeSignal::listen`]; dropping it leaves the `with` block.
    pub struct Listener<'a> {
        signal: &'a ChangeSignal,
        id: u64,
        event: Event,
    }

    impl Listener<'_> {
        /// The event `listen()` yields.
        pub fn event(&self) -> Event {
            self.event.clone()
        }
    }

    impl Drop for Listener<'_> {
        fn drop(&mut self) {
            self.signal.registered().remove(&self.id);
        }
    }

    impl ChangeSignal {
        /// A signal with no listeners and `pending` false.
        pub fn new() -> Self {
            Self::default()
        }

        fn registered(&self) -> MutexGuard<'_, BTreeMap<u64, watch::Sender<bool>>> {
            self.listeners
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        }

        /// `listen` (`change_signal.py:13`): register an event before reading, so a commit
        /// between the read and the wait still wakes it. Needs a running tokio runtime.
        pub fn listen(&self) -> Result<Listener<'_>, NoRunningLoop> {
            tokio::runtime::Handle::try_current().map_err(|_| NoRunningLoop)?;
            let (wake, event) = watch::channel(false);
            let id = self.next.fetch_add(1, Ordering::Relaxed);
            self.registered().insert(id, wake);
            Ok(Listener {
                signal: self,
                id,
                event: Event(event),
            })
        }

        /// `committed` (`change_signal.py:24`): wake every registered listener once and forget
        /// them. Waking a listener whose runtime has gone does nothing, as the original skips a
        /// closed loop.
        pub fn committed(&self) {
            let listeners = std::mem::take(&mut *self.registered());
            for wake in listeners.into_values() {
                wake.send_replace(true);
            }
        }

        /// How many listeners are registered (`len(_listeners)`).
        pub fn listener_count(&self) -> usize {
            self.registered().len()
        }
    }
}

/// Harness export: run `steps` against a new [`api::ChangeSignal`] and return what each step
/// observed (`record-env/change_signal_twin.py` documents the steps).
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    script::run(steps)
}
