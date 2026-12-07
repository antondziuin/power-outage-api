use std::sync::{Arc, Mutex};
use std::time::Duration;

use proxy_hub_rs::{
    AcquireParams, LoopbackProxyBridge, ProxyHubClient, ProxyHubConfig, ProxyHubFallbackTransport,
    ProxyHubMode, ProxyLease, UpstreamRoute, UsageReport, load_proxyhub_settings,
    save_proxyhub_settings,
};
use proxy_rs::port::api::{
    HttpProxyTransport, ProxyClient, ProxyConfig, ProxyEndpoint, ProxyFields, Timeouts, Verify,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn start_mock_proxyhub(
    proxy_port: u16,
    proxy_proto: &'static str,
    proxy_user: Option<&'static str>,
    proxy_pass: Option<&'static str>,
) -> (
    u16,
    Arc<Mutex<Vec<String>>>,
    Arc<Mutex<Vec<serde_json::Value>>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen_paths = Arc::new(Mutex::new(Vec::new()));
    let seen_reports = Arc::new(Mutex::new(Vec::new()));
    let paths_bg = Arc::clone(&seen_paths);
    let reports_bg = Arc::clone(&seen_reports);

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let paths = Arc::clone(&paths_bg);
            let reports = Arc::clone(&reports_bg);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 16384];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let raw = String::from_utf8_lossy(&buf[..n]).to_string();
                let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
                let first = head.lines().next().unwrap_or_default();
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or_default();
                let path = parts.next().unwrap_or_default().to_string();
                paths.lock().unwrap().push(format!("{method} {path}"));

                let (status, resp_body) = if path.starts_with("/api/v1/stats") {
                    (
                        "200 OK",
                        serde_json::json!({
                            "pool_alive": 120,
                            "countries_available": 10,
                            "available_by_protocol": {"http": 60, "socks5": 60},
                            "available_by_anonymity": {"elite": 100, "anonymous": 20},
                            "median_latency_ms": 320,
                            "tier": "token",
                            "reserved_top": 100,
                            "reserved_alive": 80
                        })
                        .to_string(),
                    )
                } else if path.starts_with("/api/v1/proxy") {
                    if path.contains("country=UA") {
                        (
                            "404 Not Found",
                            serde_json::json!({
                                "error": "no_working_proxy",
                                "message": "no UA proxy",
                                "checked": 4
                            })
                            .to_string(),
                        )
                    } else {
                        let url = if let (Some(u), Some(p)) = (proxy_user, proxy_pass) {
                            format!("{proxy_proto}://{u}:{p}@127.0.0.1:{proxy_port}")
                        } else {
                            format!("{proxy_proto}://127.0.0.1:{proxy_port}")
                        };
                        (
                            "200 OK",
                            serde_json::json!({
                                "proxies": [{
                                    "id": 77,
                                    "lease_id": "lease-77",
                                    "protocol": proxy_proto,
                                    "host": "127.0.0.1",
                                    "port": proxy_port,
                                    "username": proxy_user,
                                    "password": proxy_pass,
                                    "url": url,
                                    "country": "PL",
                                    "anonymity": "elite",
                                    "latency_ms": 110,
                                    "exit_ip": "127.0.0.1",
                                    "supports_https": true,
                                    "checked_at": 1796000000
                                }],
                                "checked": 2,
                                "elapsed_ms": 15
                            })
                            .to_string(),
                        )
                    }
                } else if path.starts_with("/api/v1/report") {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(body) {
                        reports.lock().unwrap().push(v);
                    }
                    (
                        "200 OK",
                        serde_json::json!({"accepted": 1, "rejected": []}).to_string(),
                    )
                } else {
                    ("404 Not Found", "{}".to_string())
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    (port, seen_paths, seen_reports)
}

async fn start_mock_http_proxy(
    required_auth: Option<&'static str>,
    reply_body: &'static str,
) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                if let Some(expected) = required_auth
                    && !head.contains(expected)
                {
                    let _ = sock
                        .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                }
                if head.starts_with("CONNECT ") {
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await;
                    let mut echo_buf = [0u8; 1024];
                    while let Ok(r) = sock.read(&mut echo_buf).await {
                        if r == 0 {
                            break;
                        }
                        if sock.write_all(&echo_buf[..r]).await.is_err() {
                            break;
                        }
                    }
                } else {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply_body}",
                        reply_body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });
        }
    });
    port
}

async fn start_mock_socks5_auth_echo(user: &'static str, pass: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                // Greeting
                let mut hdr = [0u8; 3];
                if sock.read_exact(&mut hdr).await.is_err() {
                    return;
                }
                let _ = sock.write_all(&[0x05, 0x02]).await;
                // Auth (RFC 1929)
                let mut av = [0u8; 2];
                if sock.read_exact(&mut av).await.is_err() {
                    return;
                }
                let ulen = usize::from(av[1]);
                let mut ubuf = vec![0u8; ulen];
                if sock.read_exact(&mut ubuf).await.is_err() {
                    return;
                }
                let mut plen = [0u8; 1];
                if sock.read_exact(&mut plen).await.is_err() {
                    return;
                }
                let mut pbuf = vec![0u8; usize::from(plen[0])];
                if sock.read_exact(&mut pbuf).await.is_err() {
                    return;
                }
                if ubuf != user.as_bytes() || pbuf != pass.as_bytes() {
                    let _ = sock.write_all(&[0x01, 0x01]).await;
                    return;
                }
                let _ = sock.write_all(&[0x01, 0x00]).await;
                // CONNECT request
                let mut req = [0u8; 4];
                if sock.read_exact(&mut req).await.is_err() {
                    return;
                }
                match req[3] {
                    0x01 => {
                        let mut skip = [0u8; 6];
                        let _ = sock.read_exact(&mut skip).await;
                    }
                    0x03 => {
                        let mut dlen = [0u8; 1];
                        let _ = sock.read_exact(&mut dlen).await;
                        let mut skip = vec![0u8; usize::from(dlen[0]) + 2];
                        let _ = sock.read_exact(&mut skip).await;
                    }
                    _ => return,
                }
                let _ = sock
                    .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 80])
                    .await;
                // Echo tunnel payload
                let mut buf = [0u8; 1024];
                while let Ok(r) = sock.read(&mut buf).await {
                    if r == 0 {
                        break;
                    }
                    if sock.write_all(&buf[..r]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    port
}

#[tokio::test]
async fn proxyhub_country_cascade_and_check_report() {
    let mock_proxy = start_mock_http_proxy(None, "via-proxyhub").await;
    let (hub_port, paths, reports) = start_mock_proxyhub(mock_proxy, "http", None, None).await;
    let cfg = ProxyHubConfig {
        enabled: true,
        mode: ProxyHubMode::Fallback,
        base_url: format!("http://127.0.0.1:{hub_port}"),
        api_key: "phk_test_token_12345678".to_string(),
        countries: vec!["UA".into(), "PL".into(), "DE".into()],
        allow_any_country: true,
        ..ProxyHubConfig::default()
    };
    let hub = ProxyHubClient::new(cfg);

    let leases = hub
        .acquire(&AcquireParams {
            count: 1,
            ..AcquireParams::default()
        })
        .await
        .expect("cascade should succeed on PL,DE after UA 404");
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].id, 77);
    assert_eq!(leases[0].country.as_deref(), Some("PL"));

    {
        let seen = paths.lock().unwrap();
        assert!(seen.iter().any(|p| p.contains("country=UA")));
        assert!(seen.iter().any(|p| p.contains("country=PL,DE")));
    }

    let check = hub.check().await;
    assert!(check.ok);
    assert_eq!(check.report_accepted, Some(true));
    assert_eq!(check.stats.as_ref().unwrap().pool_alive, 120);
    assert!(!reports.lock().unwrap().is_empty());

    // Async reporter batch check
    hub.start_reporter();
    let mut rep = UsageReport::for_lease(&leases[0], true);
    rep.bytes_sent = Some(1234);
    rep.bytes_received = Some(5678);
    hub.enqueue_report(rep);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    hub.stop_reporter().await;
    assert!(reports.lock().unwrap().len() >= 2);
}

#[tokio::test]
async fn loopback_bridge_routes_http_auth_socks5_auth_and_deny() {
    // 1. Static HTTP proxy with Basic auth (alice:secret -> YWxpY2U6c2VjcmV0)
    let http_proxy =
        start_mock_http_proxy(Some("Proxy-Authorization: Basic YWxpY2U6c2VjcmV0"), "ok").await;
    let static_cfg = ProxyConfig::new(ProxyFields {
        enabled: Some(true),
        host: Ok("127.0.0.1".into()),
        port: Some(i64::from(http_proxy)),
        proxy_type: Ok("http".into()),
        username: Some("alice".into()),
        password: Some("secret".into()),
        ..ProxyFields::default()
    })
    .unwrap();

    let bridge = LoopbackProxyBridge::start(UpstreamRoute::StaticHttp(static_cfg))
        .await
        .unwrap();

    // CONNECT via StaticHttp
    let mut c1 = tokio::net::TcpStream::connect(("127.0.0.1", bridge.port()))
        .await
        .unwrap();
    c1.write_all(b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n")
        .await
        .unwrap();
    let mut resp = [0u8; 64];
    let n = c1.read(&mut resp).await.unwrap();
    assert!(String::from_utf8_lossy(&resp[..n]).contains("200 Connection Established"));
    c1.write_all(b"hello-home").await.unwrap();
    let mut echo = [0u8; 10];
    c1.read_exact(&mut echo).await.unwrap();
    assert_eq!(&echo, b"hello-home");
    drop(c1);
    let (sent, recv) = bridge.take_traffic();
    assert!(sent >= 10 && recv >= 10);

    // 2. Dynamic hot-swap to ProxyHub SOCKS5 with RFC 1929 auth (no bridge restart!)
    let socks_port = start_mock_socks5_auth_echo("bob", "pw99").await;
    bridge.set_route(UpstreamRoute::ProxyHub(ProxyLease {
        id: 99,
        lease_id: "l-99".into(),
        protocol: "socks5".into(),
        host: "127.0.0.1".into(),
        port: socks_port,
        username: Some("bob".into()),
        password: Some("pw99".into()),
        url: format!("socks5://bob:pw99@127.0.0.1:{socks_port}"),
        country: Some("DE".into()),
        anonymity: Some("elite".into()),
        latency_ms: Some(50),
        exit_ip: Some("127.0.0.1".into()),
        supports_https: true,
        checked_at: None,
    }));

    let mut c2 = tokio::net::TcpStream::connect(("127.0.0.1", bridge.port()))
        .await
        .unwrap();
    c2.write_all(b"CONNECT dtek-kem.com.ua:443 HTTP/1.1\r\nHost: dtek-kem.com.ua:443\r\n\r\n")
        .await
        .unwrap();
    let n = c2.read(&mut resp).await.unwrap();
    assert!(String::from_utf8_lossy(&resp[..n]).contains("200 Connection Established"));
    c2.write_all(b"via-socks5!").await.unwrap();
    let mut echo2 = [0u8; 11];
    c2.read_exact(&mut echo2).await.unwrap();
    assert_eq!(&echo2, b"via-socks5!");
    drop(c2);
    let (sent2, recv2) = bridge.take_traffic();
    assert!(sent2 >= 11 && recv2 >= 11);

    // 3. Hot-swap to Deny -> 503
    bridge.set_route(UpstreamRoute::Deny);
    let mut c3 = tokio::net::TcpStream::connect(("127.0.0.1", bridge.port()))
        .await
        .unwrap();
    c3.write_all(b"CONNECT dtek-kem.com.ua:443 HTTP/1.1\r\nHost: dtek-kem.com.ua:443\r\n\r\n")
        .await
        .unwrap();
    let n = c3.read(&mut resp).await.unwrap();
    assert!(String::from_utf8_lossy(&resp[..n]).contains("503"));
    bridge.shutdown();
}

#[tokio::test]
async fn fallback_transport_switches_to_proxyhub_when_primary_dead() {
    let good_proxy = start_mock_http_proxy(None, "recovered-by-proxyhub").await;
    let (hub_port, _, reports) = start_mock_proxyhub(good_proxy, "http", None, None).await;
    // Closed ephemeral port as dead primary proxy
    let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);

    let primary =
        Arc::new(HttpProxyTransport::plain(ProxyEndpoint::new("127.0.0.1", dead_port)).unwrap());
    let hub = ProxyHubClient::new(ProxyHubConfig {
        enabled: true,
        mode: ProxyHubMode::Fallback,
        base_url: format!("http://127.0.0.1:{hub_port}"),
        api_key: "phk_test_fallback_123456".into(),
        ..ProxyHubConfig::default()
    });
    hub.start_reporter();

    let transport = Arc::new(ProxyHubFallbackTransport::new(
        Some(primary),
        Arc::clone(&hub),
        Verify::Default,
        "test-scope",
    ));
    let client = ProxyClient::new(
        transport,
        None,
        Timeouts {
            connect: Some(5.0),
            read: Some(5.0),
            write: Some(5.0),
            pool: Some(5.0),
        },
        false,
    )
    .with_clock(Arc::new(|| 0));
    let resp = client.get("http://example.test/schedule").await.unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(resp.text(), "recovered-by-proxyhub");

    tokio::time::sleep(Duration::from_millis(1200)).await;
    hub.stop_reporter().await;
    assert!(!reports.lock().unwrap().is_empty());
}

#[test]
fn sqlite_proxyhub_settings_roundtrip() {
    let dir = std::env::temp_dir().join(format!("ph-store-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let db = dir.join("test.db");
    let _ = std::fs::remove_file(&db);

    let cfg = ProxyHubConfig {
        enabled: true,
        mode: ProxyHubMode::Fallback,
        base_url: "https://proxy.example.invalid/".into(),
        api_key: "phk_secret_1234567890".into(),
        countries: vec!["ua".into(), "pl".into()],
        allow_any_country: false,
        protocols: vec!["socks5h".into(), "http".into()],
        anonymity: "elite".into(),
        require_https: true,
        timeout_ms: 9_000,
        max_retries: 3,
        sticky_ttl_secs: 120,
    };
    let saved = save_proxyhub_settings(&db, &cfg, "2026-12-06T12:00:00Z").unwrap();
    assert_eq!(saved.base_url, "https://proxy.example.invalid");
    assert_eq!(saved.countries, vec!["UA", "PL"]);
    assert_eq!(saved.protocols, vec!["socks5", "http"]);

    let loaded = load_proxyhub_settings(&db, &ProxyHubConfig::default()).unwrap();
    assert_eq!(loaded, saved);
    let _ = std::fs::remove_dir_all(&dir);
}
