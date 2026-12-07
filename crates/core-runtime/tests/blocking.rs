//! Tracked blocking work and the clean stop (routes plan 3.8): every task started on
//! `Blocking`, also one whose caller went away and one started during the stop, has returned
//! before `close_and_wait` does, and `shutdown_background` afterwards leaves nothing running.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use core_runtime::blocking::Blocking;

#[test]
fn the_clean_stop_waits_for_every_blocking_task() {
    let finished = Arc::new(AtomicUsize::new(0));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build();
    let Ok(runtime) = runtime else {
        unreachable!("no runtime")
    };
    let blocking = Blocking::new();
    let done = Arc::clone(&finished);
    let pool = blocking.clone();
    let waited = runtime.block_on(async move {
        // A result someone waits for.
        let value = pool.run(|| 6 * 7).await;
        assert_eq!(value.ok(), Some(42));
        // Slow writes whose callers do not wait (a request that was cancelled).
        for i in 0..4u64 {
            let done = Arc::clone(&done);
            drop(pool.spawn(move || {
                std::thread::sleep(Duration::from_millis(150 + 50 * i));
                done.fetch_add(1, Ordering::SeqCst);
            }));
        }
        // One whose caller is dropped while it runs.
        let caller = {
            let pool = pool.clone();
            let done = Arc::clone(&done);
            tokio::spawn(async move {
                pool.run(move || {
                    std::thread::sleep(Duration::from_millis(300));
                    done.fetch_add(1, Ordering::SeqCst);
                })
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        caller.abort();
        assert!(pool.len() >= 5, "{} tasks", pool.len());
        // The stop: close, then a stop step that still needs the pool, then the wait.
        let stopping = pool.clone();
        let done = Arc::clone(&done);
        let wait = tokio::spawn(async move { stopping.close_and_wait(None).await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(pool.is_closed());
        drop(pool.spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            done.fetch_add(1, Ordering::SeqCst);
        }));
        wait.await.unwrap_or(false)
    });
    assert!(waited);
    assert_eq!(finished.load(Ordering::SeqCst), 6);
    assert!(blocking.is_empty());
    runtime.shutdown_background();
}

#[test]
fn the_library_crates_pool_is_tracked() {
    let finished = Arc::new(AtomicUsize::new(0));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build();
    let Ok(runtime) = runtime else {
        unreachable!("no runtime")
    };
    let blocking = Blocking::new();
    let pool = blocking.pool();
    let tracker = blocking.clone();
    let done = Arc::clone(&finished);
    let waited = runtime.block_on(async move {
        assert_eq!(pool.run(|| "read").await.ok(), Some("read"));
        // A library crate's write whose caller went away (a cancelled request).
        let caller = {
            let (pool, done) = (pool.clone(), Arc::clone(&done));
            tokio::spawn(async move {
                pool.run(move || {
                    std::thread::sleep(Duration::from_millis(200));
                    done.fetch_add(1, Ordering::SeqCst);
                })
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        caller.abort();
        assert_eq!(tracker.len(), 1);
        tracker.close_and_wait(None).await
    });
    assert!(waited);
    assert_eq!(finished.load(Ordering::SeqCst), 1);
    assert!(blocking.is_empty());
    runtime.shutdown_background();
}

#[test]
fn the_wait_has_a_limit() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let Ok(runtime) = runtime else {
        unreachable!("no runtime")
    };
    let blocking = Blocking::new();
    let pool = blocking.clone();
    let waited = runtime.block_on(async move {
        drop(pool.spawn(|| std::thread::sleep(Duration::from_millis(500))));
        pool.close_and_wait(Some(Duration::from_millis(50))).await
    });
    assert!(!waited);
    assert_eq!(blocking.len(), 1);
    // Dropping the runtime waits for the blocking thread; the task still finishes.
    drop(runtime);
    assert!(blocking.is_empty());
}
