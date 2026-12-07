//! Name lookups on the pool `install_blocking` gives (routes plan section 3.8: core mode's clean
//! stop waits for every blocking job, a lookup in flight included). This test binary is its own
//! process, in `Mode::Any`. `localhost` is resolved by the system from its hosts table; the only
//! connection goes to a listener of this test on 127.0.0.1.

use std::sync::atomic::{AtomicUsize, Ordering};

static SPAWNED: AtomicUsize = AtomicUsize::new(0);

fn spawned() -> usize {
    SPAWNED.load(Ordering::SeqCst)
}

#[tokio::test(flavor = "multi_thread")]
async fn lookups_run_on_the_installed_pool_with_the_same_results() {
    // Before a pool is given: tokio's lookup, nothing on the counting pool.
    let before = net_guard::resolve("localhost", 80).await.unwrap();
    assert!(
        before.iter().all(|addr| addr.ip().is_loopback()),
        "{before:?}"
    );
    assert!(net_guard::install_blocking(|job| {
        SPAWNED.fetch_add(1, Ordering::SeqCst);
        tokio::task::spawn_blocking(job)
    }));
    assert_eq!(spawned(), 0);

    // A name is looked up on the pool, with tokio's result.
    let mut after = net_guard::resolve("localhost", 80).await.unwrap();
    assert_eq!(spawned(), 1);
    let mut expected = before.clone();
    after.sort();
    expected.sort();
    assert_eq!(after, expected);
    assert!(
        !net_guard::getaddrinfo("localhost", 443)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(spawned(), 2);

    // A literal is the address itself: no lookup.
    let literal = net_guard::resolve("127.0.0.1", 8080).await.unwrap();
    assert_eq!(literal, ["127.0.0.1:8080".parse().unwrap()]);
    assert_eq!(spawned(), 2);

    // `connect_host` of a name resolves on the pool too, then connects to each address in
    // turn (`::1` may be refused first).
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = tokio::spawn(async move { listener.accept().await.map(|_| ()) });
    let stream = net_guard::connect_host("localhost", port).await.unwrap();
    assert_eq!(stream.peer_addr().unwrap().port(), port);
    accepted.await.unwrap().unwrap();
    assert_eq!(spawned(), 3);
    drop(stream);
    let refused = net_guard::connect_host("127.0.0.1", port).await;
    assert!(refused.is_err(), "the listener is gone");
    assert_eq!(spawned(), 3, "a literal needs no lookup");

    // The pool is given once.
    assert!(!net_guard::install_blocking(tokio::task::spawn_blocking));
}
