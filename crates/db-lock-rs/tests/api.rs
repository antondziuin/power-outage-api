//! The API with the real clock and native thread ids, as tests/test_first_iis_incident.py checks
//! the original: owner and waiter measured while the lock is held.

use db_lock_rs::port::api::{self, ConnectionLock};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[test]
fn owner_and_waiter_are_measured_with_native_thread_ids() {
    let database = Path::new("C:/srv/api-test/dtek.db");
    api::observe_database(Some(database.to_path_buf()));
    assert!(matches!(
        api::connection_lock(Path::new("C:/srv/api-test/other.db")),
        ConnectionLock::Plain(_)
    ));
    let ConnectionLock::Observed(lock) = api::connection_lock(database) else {
        panic!("the observed database must get an ObservedLock");
    };
    api::observe_database(None);
    lock.enter();
    let waiter = {
        let lock = Arc::clone(&lock);
        std::thread::spawn(move || {
            let id = gettid::gettid();
            lock.enter();
            let _ = lock.exit();
            id
        })
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    while lock.sample().waiter_count == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    std::thread::sleep(Duration::from_millis(10));
    let snap = lock.sample();
    assert!(snap.held_ms >= 5 && snap.owner == Some(gettid::gettid()));
    assert_eq!(snap.waiter_count, 1);
    assert!(snap.waiters[0].wait_ms >= 5);
    assert!(api::samples().contains(&snap) || api::samples().iter().any(|s| s.waiter_count == 1));
    assert_eq!(lock.exit(), Ok(()));
    let waiter_id = waiter.join().unwrap_or_default();
    assert_eq!(snap.waiters[0].thread, waiter_id);
    let after = lock.sample();
    assert!(after.owner.is_none() && after.waiters.is_empty());
    assert_eq!(lock.exit(), Err(api::ReleaseUnlocked));
}

#[test]
fn paths_compare_like_pathlib() {
    let same = |a: &str, b: &str| api::same_path(Path::new(a), Path::new(b));
    assert!(same("C:/srv/dtek.db", "C:/srv/./dtek.db"));
    assert!(same("srv//dtek.db/", "./srv/dtek.db"));
    assert!(!same("C:/srv/dtek.db", "C:srv/dtek.db"));
    assert!(!same("C:/srv/x/../dtek.db", "C:/srv/dtek.db"));
    assert_eq!(same("C:/SRV/Dtek.db", "c:/srv/dtek.DB"), cfg!(windows));
}
