//! The Host check of `McpGateway` (`app/mcp_server.py:72-92,108-125`), exactly: rust/notes/
//! p3-plan.md section 2.3. Once Rust owns the bearer lockout, every request that passes
//! Python's Host check has to pass the Rust gate, and every one it refuses has to reach Python
//! untouched (its 400), so this is a port, not the conservative rule of slices 1 and 2.

use axum::http::HeaderMap;
use axum::http::header;

/// The Host of a request as `McpGateway` reads it: exactly one `Host` field, ASCII, through
/// [`authority_host`]. `None` where the original answers `400 Invalid Host header`.
pub fn request_host(headers: &HeaderMap) -> Option<String> {
    let mut fields = headers.get_all(header::HOST).iter();
    let (Some(value), None) = (fields.next(), fields.next()) else {
        return None;
    };
    // `host_headers[0].decode("ascii")`: a byte above 0x7F is a `UnicodeError`.
    let text = std::str::from_utf8(value.as_bytes())
        .ok()
        .filter(|text| text.is_ascii())?;
    authority_host(text)
}

/// `_authority_host(authority)`: the host name in lower case without a final dot, or `None`
/// where it raises `ValueError` (mcp-gateway-rs's port since slice R8, which the gateway's Origin
/// check shares).
pub use mcp_gateway_rs::port::api::authority_host;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    /// `make_fixtures.py` ran the original's `_authority_host` on each of these.
    #[test]
    fn every_authority_is_checked_as_the_original_checks_it() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("fixtures/authority_host.json")).expect("JSON");
        let cases = fixture.as_array().expect("a list");
        assert!(cases.len() > 100);
        for case in cases {
            let authority = case["authority"].as_str().expect("an authority");
            let expected = case["host"].as_str().map(str::to_string);
            assert_eq!(authority_host(authority), expected, "{authority:?}");
        }
    }

    #[test]
    fn the_request_needs_exactly_one_ascii_host_field() {
        let mut headers = HeaderMap::new();
        assert_eq!(request_host(&headers), None);
        headers.append(
            header::HOST,
            HeaderValue::from_static("Power.Harness.Test."),
        );
        assert_eq!(
            request_host(&headers).as_deref(),
            Some("power.harness.test")
        );
        headers.append(header::HOST, HeaderValue::from_static("other"));
        assert_eq!(request_host(&headers), None);
        let mut latin = HeaderMap::new();
        latin.append(
            header::HOST,
            HeaderValue::from_bytes(&[b'a', 0xE9]).expect("obs-text"),
        );
        assert_eq!(request_host(&latin), None);
    }
}
