//! Tests of the production HTTP clients against loopback servers (test-only sockets).

use super::*;
use std::io::{Read as _, Write as _};

/// One answer of a loopback server; the request head it read comes back on the channel.
fn serve_once(answer: &'static [u8]) -> (u16, std::sync::mpsc::Receiver<String>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
    let port = listener.local_addr().expect("an address").port();
    let (sender, heads) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("a connection");
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
            head.push(byte[0]);
        }
        let _ = sender.send(String::from_utf8_lossy(&head).into_owned());
        let _ = stream.write_all(answer);
    });
    (port, heads)
}

fn settings() -> Arc<Settings> {
    let vars = std::collections::HashMap::<String, String>::new();
    let root = std::env::temp_dir();
    Arc::new(Settings::from_vars(&vars, &root).expect("the default settings"))
}

/// `KyivGroupLookup._client().stream("GET", url)`: httpx's request head with the lookup's
/// client headers, and the body as it streams.
#[tokio::test]
async fn the_lookup_client_sends_and_streams_as_httpx() {
    let (port, heads) = serve_once(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 9\r\n\r\n[{\"a\":1}]",
    );
    let client = LookupClient::new(settings(), crate::edge::Clock::Real);
    let headers = group_lookup_rs::port::api::CLIENT_HEADERS
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let request = LookupRequest {
        url: format!("http://127.0.0.1:{port}/autocomplete?q=%D0%B0"),
        headers,
    };
    let mut response = client.get(request).await.expect("an answer");
    assert_eq!(response.status, 200);
    assert_eq!(response.reason.as_deref(), Some(&b"OK"[..]));
    let mut body = Vec::new();
    while let Some(chunk) = response.body.chunk().await.expect("a chunk") {
        body.extend(chunk);
    }
    assert_eq!(body, b"[{\"a\":1}]");
    let head = heads.recv().expect("the request head");
    assert_eq!(
        head,
        format!(
            "GET /autocomplete?q=%D0%B0 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: keep-alive\r\nAccept: application/json\r\nAccept-Encoding: identity\r\nUser-Agent: DTEK-Data-API/1.0\r\n\r\n"
        )
    );
}

/// A connection the server refuses is the httpx error the lookup catches.
#[tokio::test]
async fn a_refused_lookup_is_an_http_error() {
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
        listener.local_addr().expect("an address").port()
    };
    let request = LookupRequest {
        url: format!("http://127.0.0.1:{port}/x"),
        headers: Vec::new(),
    };
    let Err((class, _)) = LookupClient::new(settings(), crate::edge::Clock::Real)
        .get(request)
        .await
    else {
        panic!("a closed port answered");
    };
    assert_eq!(class, "ConnectError");
}

#[test]
fn timeouts_and_clocks() {
    let all = timeouts(10.0);
    assert_eq!(
        (all.connect, all.read, all.write, all.pool),
        (Some(10.0), Some(10.0), Some(10.0), Some(10.0))
    );
    let clock = Clock::from_test_now(Some("2026-11-20T10:00:00+02:00")).expect("a clock");
    assert_eq!(
        db_rs::port::api::iso(utc_clock(clock)()),
        "2026-11-20T08:00:00+00:00"
    );
}
