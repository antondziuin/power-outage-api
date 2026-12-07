//! Rules of `parse_proxy_list` and of the download checks that the recorded cases reach only
//! indirectly (moved from `src/port.rs`).

use proxy_import_rs::port::api::{self, ProxyProtocol};

fn one(line: &str) -> Result<api::ProxyCandidate, api::ProxyImportError> {
    let list = api::parse_proxy_list(line, "http")?;
    match (list.candidates.first(), list.errors.first()) {
        (Some(candidate), _) => Ok(candidate.clone()),
        (None, Some(error)) => Err(error.error),
        (None, None) => Err(api::ProxyImportError("no line")),
    }
}

#[test]
fn endpoint_grammar_backtracks_like_the_regex() {
    // `[^\]]+` needs one character, and a failed bracket alternative falls back to `[^:]+`.
    assert_eq!(one("[]:80"), Err(api::BAD_HOST));
    assert_eq!(one("[a]x:80"), Err(api::BAD_HOST));
    assert_eq!(one("[::1]x:80"), Err(api::EXPECTED_ENDPOINT));
    assert_eq!(one("[::1]:80").map(|c| c.host), Ok("::1".to_string()));
    assert_eq!(one("2001:db8::1:80"), Err(api::EXPECTED_ENDPOINT));
    assert_eq!(one("proxy.example:000080"), Err(api::BAD_PORT));
    assert_eq!(one("proxy.example:00080").map(|c| c.port), Ok(80));
}

#[test]
fn hosts_follow_cpython_ipaddress_and_idna() {
    assert_eq!(api::host("[::ffff:1.2.3.4]"), Ok("::ffff:1.2.3.4".into()));
    assert_eq!(api::host("::1"), Err(api::IPV6_NEEDS_BRACKETS));
    assert_eq!(api::host("[1.2.3.4]"), Err(api::BAD_HOST));
    assert_eq!(api::host("01.2.3.4"), Err(api::BAD_HOST));
    // Arabic-Indic digits are decimal for str.isdecimal: rejected like a bad IPv4 address.
    assert_eq!(api::host("\u{661}\u{662}.\u{663}"), Err(api::BAD_HOST));
    assert_eq!(api::host("\u{661}\u{662}.a"), Ok("xn--9hbc.a".into()));
    // IDNA 2003: sharp s maps to "ss"; a zero-width space and a BOM map to nothing.
    assert_eq!(api::host("fa\u{df}.example"), Ok("fass.example".into()));
    assert_eq!(api::host("\u{feff}1.2.3.4"), Ok("1.2.3.4".into()));
    assert_eq!(api::host("proxy.example."), Ok("proxy.example".into()));
    assert_eq!(
        api::host("proxy\u{3002}example\u{ff61}"),
        Err(api::BAD_HOST)
    );
    assert_eq!(api::host("a_b.example"), Err(api::BAD_HOST));
    assert_eq!(api::host("proxy\u{1c}x"), Err(api::BAD_HOST));
}

#[test]
fn protocol_names_use_python_strip_and_lower() {
    assert_eq!(api::protocol("\u{1c}HTTP\u{3000}"), Ok(ProxyProtocol::Http));
    assert_eq!(api::protocol("SOC\u{212a}S5"), Ok(ProxyProtocol::Socks5h));
    assert_eq!(api::protocol("socks4a"), Ok(ProxyProtocol::Socks4));
    assert_eq!(api::protocol("h\u{130}ttp"), Err(api::UNSUPPORTED_PROTOCOL));
}

#[test]
fn percent_decoding_is_per_ascii_run() {
    assert_eq!(
        one("u:%C3%A9@proxy.example:80").map(|c| c.credentials.map(|c| c.password)),
        Ok(Some("\u{e9}".to_string()))
    );
    assert_eq!(
        one("u:%C3\u{e9}@proxy.example:80"),
        Err(api::BAD_AUTH_ENCODING)
    );
    assert_eq!(one("u:%4@proxy.example:80"), Err(api::BAD_AUTH_ENCODING));
    assert_eq!(one("u:%00@proxy.example:80"), Err(api::BAD_CREDENTIALS));
}

#[test]
fn two_grammars_that_disagree_are_ambiguous() {
    assert_eq!(one("name:123:pa@proxy.example:80"), Err(api::AMBIGUOUS));
    assert_eq!(
        one("name:pa@ss@proxy.example:80").map(|c| c.credentials.map(|c| c.password)),
        Ok(Some("pa@ss".to_string()))
    );
}

#[test]
fn limits_count_utf8_bytes_and_unique_entries() {
    let exact = format!("#{}a", "\u{44f}".repeat(131_071));
    assert_eq!(exact.len(), api::MAX_PROXY_LIST_BYTES);
    assert!(api::parse_proxy_list(&exact, "http").is_ok());
    let bom = format!("\u{feff}{}", "#".repeat(api::MAX_PROXY_LIST_BYTES - 2));
    assert_eq!(
        api::parse_proxy_list(&bom, "http"),
        Err(api::LIST_TOO_LARGE)
    );
    let lines: Vec<String> = (1..=1000).map(|p| format!("proxy.example:{p}")).collect();
    let list = api::parse_proxy_list(&format!("{}\nproxy.example:1", lines.join("\n")), "http");
    assert_eq!(
        list.map(|l| (l.candidates.len(), l.duplicates)),
        Ok((1000, 1))
    );
    let over = format!("{}\nproxy.example:1001", lines.join("\n"));
    assert_eq!(
        api::parse_proxy_list(&over, "http"),
        Err(api::TOO_MANY_PROXIES)
    );
}

#[test]
fn lines_split_only_on_newline_and_strip_python_whitespace() {
    let list = api::parse_proxy_list(
        "\u{feff}\u{3000}1.2.3.4:80\r\n\r\n#x\n1.2.3.4:80\u{2028}5.6.7.8:80",
        "http",
    )
    .unwrap_or_default();
    assert_eq!(list.candidates.len(), 1);
    assert_eq!(list.candidates[0].line, 1);
    assert_eq!(
        list.errors,
        vec![api::LineError {
            line: 4,
            error: api::BAD_FORMAT
        }]
    );
}

#[test]
fn download_checks() {
    let url = api::download_url("https://LISTS.example:00443/a?t=1");
    assert_eq!(
        url.map(|u| (u.url, u.host, u.port)),
        Ok((
            "https://lists.example/a?t=1".into(),
            "lists.example".into(),
            443
        ))
    );
    assert_eq!(
        api::download_url("https://[::1]:8443").map(|u| u.url),
        Ok("https://[::1]:8443/".into())
    );
    for bad in [
        "http://a.example/",
        "https://u@a.example/",
        "https://a.example/#f",
        "https://a.example:0/",
        // A non-ASCII path or query, refused before any lookup (b2a542a).
        "https://a.example/ж",
        "https://a.example/a?q=é",
    ] {
        assert_eq!(api::download_url(bad), Err(api::BAD_DOWNLOAD_URL), "{bad}");
    }
    assert!(api::public_ip("8.8.8.8") && !api::public_ip("::ffff:10.0.0.1"));
    assert!(!api::public_ip("2002:0a00:0001::1") && !api::public_ip("ff02::1"));
    assert_eq!(
        api::check_addresses(["8.8.8.8".to_string(), "8.8.8.8".to_string()]),
        Ok(vec!["8.8.8.8".to_string()])
    );
    assert_eq!(
        api::check_addresses(["8.8.8.8".to_string(), "fd00::1".to_string()]),
        Err(api::NOT_PUBLIC)
    );
    let head = |status, headers: &[(&str, &str)]| {
        let headers: Vec<(Vec<u8>, Vec<u8>)> = headers
            .iter()
            .map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec()))
            .collect();
        api::check_response_head(status, &headers)
    };
    assert_eq!(head(302, &[]), Err(api::REDIRECT_REFUSED));
    assert_eq!(head(204, &[]), Err(api::NOT_A_LIST));
    assert_eq!(
        head(200, &[("Content-Encoding", " GZIP ")]),
        Err(api::COMPRESSED)
    );
    assert_eq!(
        head(200, &[("Content-Encoding", "\x0bidentity\x0b")]),
        Ok(())
    );
    assert_eq!(
        head(200, &[("Content-Length", "262145")]),
        Err(api::LIST_TOO_LARGE)
    );
    assert_eq!(head(200, &[("Content-Length", "0000262144")]), Ok(()));
    assert_eq!(
        api::decode_body(b"\xef\xbb\xbfa\xef\xbb\xbf"),
        Ok("a\u{feff}".into())
    );
    assert_eq!(api::decode_body(b"\xff"), Err(api::DOWNLOAD_FAILED));
}
