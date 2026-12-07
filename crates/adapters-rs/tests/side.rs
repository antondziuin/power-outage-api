//! Every built-in adapter builds its fetcher in the environment of the side it is built beside
//! (`BrowserSide::env`): the source service's hooks, provider log and clock, which core mode sets
//! to its own (routes plan V1b). Checked end to end against a loopback server: the provider
//! requests reach the side's `record`, Mykolaiv's `fetched_at` is the side's `utcnow`
//! (`datetime.now(timezone.utc)` under POWER_TEST_NOW), not the real clock, and each fetcher's
//! cookie jar judges expiry at the side's `utcnow` (http.cookiejar reads `time.time()`, which
//! POWER_TEST_NOW freezes in the original).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use adapters_rs::port::api::{Browsers, FetchEnv, Settings, get_adapter};
use fetchers_rs::port::api::BrowserEnv;
use logs_rs::port::api::ProviderRequest;

/// The frozen instant of the side's clock, years away from the real now.
const FROZEN: &str = "2031-05-06T07:08:09Z";

/// The cookies of each adapter's first answer: `old` expired before FROZEN but is still valid at
/// the real now; `new` is valid at both. A jar on the side's clock sends `new=1` alone.
const COOKIES: [&str; 2] = [
    "old=1; Path=/; Expires=Tue, 01 Jan 2030 00:00:00 GMT",
    "new=1; Path=/; Expires=Sun, 01 Jan 2040 00:00:00 GMT",
];

/// The request of each adapter that follows the answer setting [`COOKIES`].
const AFTER_COOKIES: [(&str, &str); 3] = [
    ("dtek", "/dtek/page"),
    ("mykolaiv", "/api/outage-queue/by-type/3/next"),
    ("oe_outage", "/oe.json"),
];

/// Every request the server read: its path and its `Cookie` field.
type Seen = Arc<Mutex<Vec<(String, Option<String>)>>>;

/// The answer to the `n`-th request (from 0) of `path`: (status line, extra fields, type, body).
fn answer(root: &str, path: &str, n: usize) -> (&'static str, Vec<String>, &'static str, String) {
    let cookies = || COOKIES.iter().map(|c| format!("Set-Cookie: {c}")).collect();
    let json = "application/json";
    match path {
        "/dtek" => {
            let mut fields: Vec<String> = cookies();
            fields.push(format!("Location: {root}/dtek/page"));
            ("302 Found", fields, "text/html", String::new())
        }
        "/dtek/page" => {
            let page = "<script>DisconSchedule.streets = []</script>".to_string();
            ("200 OK", vec![], "text/html", page)
        }
        "/api/outage-queue/by-type/3" => {
            let mut fields: Vec<String> = cookies();
            fields.push(format!("Location: {root}{path}/next"));
            ("302 Found", fields, json, String::new())
        }
        // OE retries a 5xx once: the second request carries what the first answer set.
        "/oe.json" if n == 0 => ("500 Internal Server Error", cookies(), json, "{}".into()),
        "/oe.json" => ("200 OK", vec![], json, "{}".into()),
        _ => ("200 OK", vec![], json, "[]".into()),
    }
}

/// A loopback server answering by path ([`answer`]) and noting each request in `seen`.
fn serve(seen: Seen) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    let root = format!("http://127.0.0.1:{port}");
    std::thread::spawn(move || {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).is_ok_and(|n| n == 1) {
                head.push(byte[0]);
            }
            let text = String::from_utf8_lossy(&head);
            let path = text.split(' ').nth(1).unwrap_or("/").to_string();
            let cookie = text.split("\r\n").find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("cookie")
                    .then(|| value.trim().to_string())
            });
            seen.lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((path.clone(), cookie));
            let count = counts.entry(path.clone()).or_default();
            let (status, fields, kind, body) = answer(&root, &path, *count);
            *count += 1;
            let mut answer = format!("HTTP/1.1 {status}\r\ncontent-type: {kind}\r\n");
            for field in fields {
                answer.push_str(&format!("{field}\r\n"));
            }
            answer.push_str(&format!(
                "content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            ));
            let _ = stream.write_all(answer.as_bytes());
        }
    });
    port
}

fn settings(fetcher: &str, source_url: &str) -> Arc<Settings> {
    let vars: std::collections::BTreeMap<String, String> = Default::default();
    let mut settings = Settings::from_vars(&vars, std::path::Path::new(".")).expect("defaults");
    settings.fetcher = fetcher.into();
    settings.source_url = source_url.into();
    Arc::new(settings)
}

/// A side whose environment records every provider request in `seen` and reads `FROZEN`.
fn side(seen: &Arc<Mutex<Vec<String>>>) -> Browsers {
    let frozen: jiff::Timestamp = FROZEN.parse().expect("instant");
    let mut env = FetchEnv::default();
    let log = Arc::clone(seen);
    env.record = Arc::new(move |request: ProviderRequest| {
        log.lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(request.target);
    });
    env.proxy_hooks.utcnow = Arc::new(move || frozen);
    Browsers {
        pool: None,
        env,
        browser_env: BrowserEnv::default(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_adapter_fetches_in_the_environment_of_its_side() {
    let requests: Seen = Arc::default();
    let port = serve(Arc::clone(&requests));
    let root = format!("http://127.0.0.1:{port}");
    let mut problems = Vec::new();
    for (adapter, url) in [
        ("dtek", format!("{root}/dtek")),
        ("mykolaiv", format!("{root}/")),
        ("oe_outage", format!("{root}/oe.json")),
    ] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut built = get_adapter(adapter).expect("a built-in adapter");
        let fetcher = built
            .build_fetcher(settings("http", &url), &side(&seen))
            .expect("fetcher");
        let fetched = fetcher.fetch(&url).await.expect("fetched");
        let targets = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if targets.is_empty() || !targets.iter().all(|t| t.starts_with(&root)) {
            problems.push(format!("{adapter}: the side's record saw {targets:?}"));
        }
        let frozen = r#""fetched_at": "2031-05-06T07:08:09+00:00"}"#;
        if adapter == "mykolaiv" && !fetched.html.ends_with(frozen) {
            problems.push(format!(
                "{adapter}: fetched_at not the side's: {}",
                fetched.html
            ));
        }
    }
    let requests = requests.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for (adapter, path) in AFTER_COOKIES {
        let cookies: Vec<_> = requests.iter().filter(|(p, _)| p == path).collect();
        let last = cookies.last().and_then(|(_, cookie)| cookie.as_deref());
        if last != Some("new=1") {
            problems.push(format!("{adapter}: {path} sent the cookies {cookies:?}"));
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}
