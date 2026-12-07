//! Before `install` the process's guard is in `any` mode: the guarded calls are the plain tokio
//! and std calls, nothing is refused and nothing is logged (door mode and every existing test).
//! Only check functions see public addresses here; connections go to 127.0.0.1 only.

use std::net::SocketAddr;
use std::time::Duration;

use net_guard::Mode;

#[test]
fn nothing_is_refused_before_install() {
    assert_eq!(net_guard::mode(), Mode::Any);
    for host in [
        "1.1.1.1",
        "::ffff:1.1.1.1",
        "example.com",
        "",
        "foo.localhost",
    ] {
        net_guard::check_host(host, 443).unwrap();
    }
    net_guard::check_launch("chrome").unwrap();
    let addr: SocketAddr = "1.1.1.1:443".parse().unwrap();
    assert_eq!(net_guard::guard().check_connect(addr), Ok(()));
}

#[tokio::test]
async fn calls_are_the_plain_ones() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accept = tokio::spawn(async move {
        for _ in 0..2 {
            drop(listener.accept().await.unwrap());
        }
    });
    drop(net_guard::connect(addr).await.unwrap());
    drop(
        net_guard::connect_host("127.0.0.1", addr.port())
            .await
            .unwrap(),
    );
    accept.await.unwrap();
    let plain: Vec<SocketAddr> = tokio::net::lookup_host(("127.0.0.1", 80))
        .await
        .unwrap()
        .collect();
    assert_eq!(net_guard::resolve("127.0.0.1", 80).await.unwrap(), plain);
    assert_eq!(
        net_guard::getaddrinfo("127.0.0.1", 80).await.unwrap(),
        plain
    );
    // A closed loopback port gives the plain error.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    let error = net_guard::connect_std_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_secs(3),
    )
    .unwrap_err();
    assert!(net_guard::refusal(&error).is_none(), "{error}");
}
