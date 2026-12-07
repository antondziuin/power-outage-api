//! The process's guard after `install(Mode::Loopback, ..)` (this test binary is its own
//! process). Refused calls come back with the refusal inside the error, which only the guard
//! puts there: an attempt that reached a socket or a resolver would fail otherwise or succeed.
//! The only connections made go to listeners of this test on 127.0.0.1.

use std::net::SocketAddr;
use std::sync::{Mutex, Once};
use std::time::Duration;

use net_guard::{Mode, Refused};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
static INSTALL: Once = Once::new();

fn installed() {
    INSTALL.call_once(|| {
        assert_eq!(net_guard::mode(), Mode::Any);
        net_guard::install(Mode::Loopback, |line| {
            LINES.lock().unwrap().push(line.into())
        })
        .unwrap();
    });
    assert_eq!(net_guard::mode(), Mode::Loopback);
}

fn logged(line: &str) -> bool {
    LINES.lock().unwrap().iter().any(|l| l == line)
}

fn refused(error: &std::io::Error) -> Refused {
    net_guard::refusal(error)
        .unwrap_or_else(|| panic!("not a refusal: {error}"))
        .clone()
}

#[test]
fn a_second_install_is_refused() {
    installed();
    let again = net_guard::install(Mode::Any, |_| {});
    assert_eq!(again, Err(net_guard::AlreadyInstalled(Mode::Loopback)));
    assert_eq!(net_guard::mode(), Mode::Loopback);
}

#[tokio::test]
async fn public_addresses_are_refused_before_any_socket() {
    installed();
    for text in [
        "1.1.1.1:443",
        "[::ffff:1.1.1.1]:443",
        "[2606:4700:4700::1111]:853",
    ] {
        let addr: SocketAddr = text.parse().unwrap();
        let error = net_guard::connect(addr).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionRefused);
        assert_eq!(refused(&error), Refused::Connect(addr));
        assert!(logged(&format!(
            "net-guard: refused connect to {addr} (POWER_OUTBOUND=loopback)"
        )));
        let error = net_guard::connect_std_timeout(&addr, Duration::from_secs(1)).unwrap_err();
        assert_eq!(refused(&error), Refused::Connect(addr));
    }
    // A literal is not looked up: it is refused as the connection it would become.
    let error = net_guard::connect_host("1.1.1.1", 443).await.unwrap_err();
    assert_eq!(
        refused(&error),
        Refused::Connect("1.1.1.1:443".parse().unwrap())
    );
    let found = net_guard::resolve("1.1.1.1", 443).await.unwrap();
    assert_eq!(found, vec!["1.1.1.1:443".parse::<SocketAddr>().unwrap()]);
    // getaddrinfo refuses a literal, as hermetic.py's guard does.
    let error = net_guard::getaddrinfo("1.1.1.1", 443).await.unwrap_err();
    assert_eq!(refused(&error).class(), "gaierror");
}

#[tokio::test]
async fn names_other_than_localhost_are_refused_before_any_lookup() {
    installed();
    let idna = format!("b{}cher.example", char::from_u32(0xFC).unwrap());
    for name in [
        "example.com",
        "xn--bcher-kva.example",
        idna.as_str(),
        "mtalk.google.com",
    ] {
        let expected = Refused::Lookup {
            host: name.to_string(),
            port: 443,
        };
        let error = net_guard::resolve(name, 443).await.unwrap_err();
        assert_eq!(refused(&error), expected);
        let error = net_guard::getaddrinfo(name, 443).await.unwrap_err();
        assert_eq!(refused(&error), expected);
        let error = net_guard::connect_host(name, 443).await.unwrap_err();
        assert_eq!(refused(&error), expected);
        let error = net_guard::check_host(name, 443).unwrap_err();
        assert_eq!(refused(&error), expected);
        assert!(logged(&format!(
            "net-guard: refused lookup of {} port 443 (POWER_OUTBOUND=loopback)",
            py_text_repr(name)
        )));
    }
    let error = net_guard::check_launch("chrome").unwrap_err();
    assert_eq!(refused(&error), Refused::Launch("chrome".into()));
    assert!(logged(
        "net-guard: refused browser launch of 'chrome' (POWER_OUTBOUND=loopback)"
    ));
}

/// Python's repr of the names above (plain quotes; the umlaut is printable).
fn py_text_repr(name: &str) -> String {
    format!("'{name}'")
}

#[tokio::test]
async fn loopback_connections_go_through() {
    installed();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(b"ok").await.unwrap();
        }
    });
    let mut answers = Vec::new();
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut streams = vec![net_guard::connect(addr).await.unwrap()];
    streams.push(net_guard::connect_host("127.0.0.1", port).await.unwrap());
    // localhost may resolve to ::1 first, where nothing listens: the next address answers.
    streams.push(net_guard::connect_host("localhost", port).await.unwrap());
    for mut stream in streams {
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await.unwrap();
        answers.push(answer);
    }
    server.await.unwrap();
    assert_eq!(answers, vec![b"ok".to_vec(); 3]);
    let found = net_guard::getaddrinfo("localhost", port).await.unwrap();
    assert!(
        found.iter().all(|a| net_guard::loopback_ip(a.ip())),
        "{found:?}"
    );
    for host in ["127.0.0.1", "::1", "0.0.0.0", "localhost", "[::1]"] {
        net_guard::check_host(host, port).unwrap();
    }
    // Other tests log in parallel: look for lines about this port or localhost only.
    let lines = LINES.lock().unwrap();
    let ours = lines
        .iter()
        .filter(|l| l.contains(&format!(":{port} ")) || l.contains(&format!("port {port} ")))
        .chain(lines.iter().filter(|l| l.contains("localhost")));
    assert_eq!(ours.count(), 0, "an allowed call logged: {lines:?}");
}

#[test]
fn std_connections_to_loopback_go_through() {
    installed();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stream = net_guard::connect_std_timeout(&addr, Duration::from_secs(3)).unwrap();
    drop(stream);
    drop(listener.accept().unwrap());
}
