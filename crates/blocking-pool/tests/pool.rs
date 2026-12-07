//! `BlockingPool` against `tokio::task::spawn_blocking`, which it replaces in the library crates:
//! same results, same `JoinError`s, and every job seen by an injected spawner.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use blocking_pool::{BlockingPool, Job};

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn the_plain_pool_returns_the_value_from_another_thread() {
    let here = std::thread::current().id();
    let pool = BlockingPool::default();
    let (value, there) = pool
        .run(|| (6 * 7, std::thread::current().id()))
        .await
        .unwrap();
    assert_eq!(value, 42);
    assert_ne!(there, here);
    assert_eq!(format!("{pool:?}"), "BlockingPool");
}

#[tokio::test]
async fn a_panic_is_the_join_error_spawn_blocking_gives() {
    let ours = BlockingPool::plain()
        .run(|| -> u8 { panic!("boom") })
        .await
        .unwrap_err();
    let theirs = tokio::task::spawn_blocking(|| -> u8 { panic!("boom") })
        .await
        .unwrap_err();
    assert!(ours.is_panic() && theirs.is_panic());
    let text = |e: tokio::task::JoinError| *e.into_panic().downcast::<&str>().unwrap();
    assert_eq!(text(ours), text(theirs));
}

#[tokio::test]
async fn an_injected_spawner_sees_every_job() {
    let seen = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&seen);
    let pool = BlockingPool::new(move |job: Job| {
        counted.fetch_add(1, Ordering::SeqCst);
        tokio::task::spawn_blocking(job)
    });
    let copy = pool.clone();
    assert_eq!(pool.run(|| "a").await.unwrap(), "a");
    assert_eq!(copy.run(|| vec![1, 2]).await.unwrap(), vec![1, 2]);
    let result: Result<(), String> = pool.run(|| Err("no".to_string())).await.unwrap();
    assert_eq!(result, Err("no".to_string()));
    assert_eq!(seen.load(Ordering::SeqCst), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_dropped_caller_does_not_stop_the_work() {
    let done = Arc::new(AtomicUsize::new(0));
    let flag = Arc::clone(&done);
    let pool = BlockingPool::plain();
    let work = pool.run(move || {
        std::thread::sleep(Duration::from_millis(100));
        flag.store(1, Ordering::SeqCst);
    });
    // The caller gives up before the work ends.
    assert!(
        tokio::time::timeout(Duration::from_millis(10), work)
            .await
            .is_err()
    );
    for _ in 0..100 {
        if done.load(Ordering::SeqCst) == 1 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the work stopped with its caller");
}
