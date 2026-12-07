//! The API as app/telegram_changes.py uses it: a long poll registers, a writer thread commits,
//! the poll wakes; a listener registered after the commit waits for the next one.

use change_signal_rs::port::api::{ChangeSignal, NoRunningLoop};
use std::sync::Arc;
use std::time::Duration;

#[test]
fn a_commit_on_another_thread_wakes_a_waiting_poll() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_time()
        .build();
    let Ok(runtime) = runtime else {
        panic!("no tokio runtime");
    };
    let signal = Arc::new(ChangeSignal::new());
    let woken = runtime.block_on(async {
        let listener = signal.listen().map_err(|e| e.to_string())?;
        let mut event = listener.event();
        let writer = {
            let signal = Arc::clone(&signal);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                signal
                    .pending
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                signal.committed();
            })
        };
        let woken = tokio::time::timeout(Duration::from_secs(5), event.wait()).await;
        let _ = writer.join();
        assert_eq!(signal.listener_count(), 0);
        let late = signal.listen().map_err(|e| e.to_string())?;
        let mut late_event = late.event();
        let late_wait = tokio::time::timeout(Duration::from_millis(20), late_event.wait()).await;
        assert!(late_wait.is_err() && !late_event.is_set());
        drop(late);
        assert_eq!(signal.listener_count(), 0);
        Ok::<bool, String>(woken.is_ok() && event.is_set())
    });
    assert_eq!(woken, Ok(true));
}

#[test]
fn listen_needs_a_runtime() {
    let signal = ChangeSignal::new();
    assert_eq!(signal.listen().err(), Some(NoRunningLoop));
    signal.committed();
    assert_eq!(signal.listener_count(), 0);
}
