//! Finishing a Rust answer (E2 of rust/notes/p3-plan.md, section 2.2; ADR-028).
//!
//! The glue hands over the response as Starlette built it: status, the raw header list in
//! Starlette's order, the body. Here it gets what the layers around the route add in the
//! original, in their order:
//!
//! 1. `SecurityHeaders` (`app/security_headers.py:85-92`): each security header set in place as
//!    `MutableHeaders.__setitem__` does, a new name at the end; no `x-frame-options` on the
//!    Telegram paths (`security_headers_rs::port::api::apply`);
//! 2. uvicorn's `date` in front of everything (`--no-server-header`, so no `server`);
//! 3. the reason phrase of Python's `http.HTTPStatus`, which hyper writes only when it is given.
//!
//! Proxied responses are not touched (ADR-025).

use axum::body::Body;
use axum::http::StatusCode;
use axum::http::header::{HeaderMap, HeaderName, HeaderValue};
use axum::response::Response;
use hyper::ext::ReasonPhrase;
use starlette_compat::RawHeaders;
use starlette_compat::uvicorn::reason_phrase;

use crate::log::log;

/// The mark of a Rust answer: the route path the security headers are chosen by, and the
/// header fields in Starlette's order. The response's own header map stays empty until
/// [`finish`].
#[derive(Debug, Clone)]
pub struct Answered {
    pub route_path: String,
    pub fields: Vec<(HeaderName, HeaderValue)>,
}

/// Whether `headers` can go out in its order through a `HeaderMap`: every name is valid, every
/// value is a valid field value, and no name repeats (the map would group repeated names).
pub fn convertible(headers: &RawHeaders) -> Option<Vec<(HeaderName, HeaderValue)>> {
    let mut fields: Vec<(HeaderName, HeaderValue)> = Vec::with_capacity(headers.len());
    for (name, value) in headers.fields() {
        let name = HeaderName::from_bytes(name).ok()?;
        let value = HeaderValue::from_bytes(value).ok()?;
        if fields.iter().any(|(seen, _)| *seen == name) {
            return None;
        }
        fields.push((name, value));
    }
    Some(fields)
}

/// The head a Rust answer goes out with: `date`, then the glue's fields after the security
/// headers were set on them. Every name is lower case, as uvicorn writes them.
pub fn head(
    fields: &[(HeaderName, HeaderValue)],
    route_path: &str,
    date: &str,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut raw: Vec<(Vec<u8>, Vec<u8>)> = fields
        .iter()
        .map(|(name, value)| (name.as_str().as_bytes().to_vec(), value.as_bytes().to_vec()))
        .collect();
    security_headers_rs::port::api::apply(&mut raw, route_path);
    let mut head = Vec::with_capacity(raw.len() + 1);
    head.push((b"date".to_vec(), date.as_bytes().to_vec()));
    head.extend(raw);
    head
}

/// Finishes a response marked [`Answered`]; any other response is returned as it is.
pub fn finish(mut response: Response, date: &str) -> Response {
    let Some(answered) = response.extensions_mut().remove::<Answered>() else {
        return response;
    };
    let mut headers = HeaderMap::with_capacity(answered.fields.len() + 5);
    for (name, value) in head(&answered.fields, &answered.route_path, date) {
        match (
            HeaderName::from_bytes(&name),
            HeaderValue::from_bytes(&value),
        ) {
            (Ok(name), Ok(value)) => {
                headers.append(name, value);
            }
            // The glue's fields were checked by `convertible`, the security headers and the
            // date are ASCII: this is a bug of the door, not of the request.
            _ => return internal_error("a finished header field is not valid"),
        }
    }
    *response.headers_mut() = headers;
    let phrase = reason_phrase(response.status().as_u16());
    if !phrase.is_empty()
        && let Ok(phrase) = ReasonPhrase::try_from(phrase.as_bytes())
    {
        response.extensions_mut().insert(phrase);
    }
    response
}

fn internal_error(problem: &str) -> Response {
    log!("edge: {problem}");
    let mut response = Response::new(Body::from("front door: internal error\n"));
    *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATE: &str = "Fri, 20 Nov 2026 08:00:00 GMT";
    const CSP: &str = "default-src 'none'; base-uri 'none'; object-src 'none'; frame-ancestors 'none'; form-action 'self'; script-src 'self'; script-src-attr 'none'; style-src 'self' 'unsafe-inline'; style-src-elem 'self'; style-src-attr 'unsafe-inline'; img-src 'self' data:; font-src 'self' data:; connect-src 'self'; frame-src 'none'; worker-src 'none'; manifest-src 'self'";

    fn raw(pairs: &[(&str, &str)]) -> RawHeaders {
        RawHeaders::from_fields(
            pairs
                .iter()
                .map(|(name, value)| (name.as_bytes().to_vec(), value.as_bytes().to_vec()))
                .collect(),
        )
    }

    fn text(head: &[(Vec<u8>, Vec<u8>)]) -> Vec<(String, String)> {
        head.iter()
            .map(|(name, value)| {
                (
                    String::from_utf8_lossy(name).into_owned(),
                    String::from_utf8_lossy(value).into_owned(),
                )
            })
            .collect()
    }

    fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        expected
            .iter()
            .map(|(n, v)| ((*n).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn date_first_then_starlettes_fields_then_the_security_headers() {
        let fields = convertible(&raw(&[
            ("cache-control", "no-cache"),
            ("content-length", "3"),
        ]))
        .unwrap();
        assert_eq!(
            text(&head(&fields, "/styles.css", DATE)),
            pairs(&[
                ("date", DATE),
                ("cache-control", "no-cache"),
                ("content-length", "3"),
                ("content-security-policy", CSP),
                ("x-content-type-options", "nosniff"),
                ("referrer-policy", "no-referrer"),
                ("x-frame-options", "DENY"),
            ])
        );
    }

    #[test]
    fn existing_security_fields_are_overwritten_in_place() {
        let fields = convertible(&raw(&[
            ("cache-control", "no-cache"),
            ("x-frame-options", "DENY"),
            ("content-security-policy", "frame-ancestors 'none'"),
            ("content-type", "text/html; charset=utf-8"),
        ]))
        .unwrap();
        assert_eq!(
            text(&head(&fields, "/login", DATE)),
            pairs(&[
                ("date", DATE),
                ("cache-control", "no-cache"),
                ("x-frame-options", "DENY"),
                ("content-security-policy", CSP),
                ("content-type", "text/html; charset=utf-8"),
                ("x-content-type-options", "nosniff"),
                ("referrer-policy", "no-referrer"),
            ])
        );
    }

    #[test]
    fn the_telegram_paths_lose_x_frame_options() {
        let fields = convertible(&raw(&[("x-frame-options", "DENY")])).unwrap();
        let head = text(&head(&fields, "/telegram", DATE));
        assert!(
            head.iter().all(|(name, _)| name != "x-frame-options"),
            "{head:?}"
        );
        assert!(
            head[1]
                .1
                .contains("https://telegram.org/js/telegram-web-app.js")
        );
    }

    #[test]
    fn heads_a_header_map_cannot_keep_in_order_are_refused() {
        assert!(convertible(&raw(&[("a", "1"), ("b", "2"), ("a", "3")])).is_none());
        assert!(convertible(&raw(&[("bad name", "1")])).is_none());
        assert!(convertible(&raw(&[("a", "x\ny")])).is_none());
        // latin-1 bytes are valid field values (obs-text).
        assert!(convertible(&RawHeaders::from_fields(vec![(b"a".to_vec(), vec![0xe9])])).is_some());
    }

    #[test]
    fn an_unmarked_response_is_left_alone() {
        let mut response = Response::new(Body::empty());
        response
            .headers_mut()
            .insert("x-original", HeaderValue::from_static("1"));
        let response = finish(response, DATE);
        assert_eq!(response.headers().len(), 1);
        assert!(response.extensions().get::<ReasonPhrase>().is_none());
    }
}
