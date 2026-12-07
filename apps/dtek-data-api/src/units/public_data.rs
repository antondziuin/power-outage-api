//! Glue from the front door to `public-data-rs`: `GET /api/v1/today`, `/schedule`, `/groups`
//! and `/messages` (`app/main.py:705-879`) with the public response cache
//! (`app/request_security.py:214-278`); slice 4 of rust/notes/p3-plan.md.
//!
//! The four paths are in `PUBLIC_DATA_PATHS`: the public limiter counts them, and since slice 3
//! the Rust edge owns that bucket (ADR-031 D10). So a request reaches Rust only when the Rust
//! gate screened it (`edge::gated`, decision `Public`); without the gate (its switch
//! `RUST_ANYTHING_UNIT_ADMIN_GATE=original`, or a gate that could not start) the original
//! answers, and counts it in its own bucket. The answer is computed on a blocking thread from
//! the door's read-only SQLite connection (`edge::Context::public_data`); any place where the
//! original would raise, or where the port does not follow Python's dynamic typing, hands the
//! request to the original (E4), which answers it as if the door had not looked.
//!
//! A request handed back with a cache key goes through the original's own public cache, which
//! may keep that answer. The key is then delegated (`PublicData::handed_back`) when the request
//! is handed back and again when the original's answer has ended (it stores the answer before
//! it sends the last of its body), so that the same key goes to the original while its entry
//! may live, and the two caches answer as the original's one would (ADR-031 D7).

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use admin_auth_rs::port::api::Decision;
use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::response::Response;
use hyper::body::{Frame, SizeHint};
use public_data_rs::port::api::{self, Key, PublicData};

use crate::edge;

/// `route` is the route as wired (`GET /api/v1/today`); these routes have no path parameters.
pub async fn handle(route: &str, _params: HashMap<String, String>, req: Request) -> Response {
    let (Some(admitted), Some(gated)) = (edge::admitted(&req).cloned(), edge::gated(&req).cloned())
    else {
        return edge::to_original(req).await;
    };
    let (Some(route_path), Some(path), Some(public)) = (
        edge::route_path(&req),
        route.strip_prefix("GET "),
        admitted.context.public_data.clone(),
    ) else {
        return edge::to_original(req).await;
    };
    if gated.decision != Decision::Public || route_path != path {
        return edge::to_original(req).await;
    }
    let path = path.to_string();
    let raw_query = req.uri().query().unwrap_or_default().to_string();
    let bypass = api::bypasses_cache(
        req.headers()
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_bytes())),
    );
    let data = Arc::clone(&public);
    let answer = crate::core::blocking(&req, move || {
        data.answer_with_key(&path, &raw_query, bypass)
    })
    .await;
    let (key, response) = match answer {
        Ok((key, Ok(response))) => (key, edge::answer(req, response, route_path).await),
        Ok((Some(key), Err(_))) => {
            public.handed_back(key.clone());
            (Some(key), edge::to_original(req).await)
        }
        _ => return edge::to_original(req).await,
    };
    match key {
        // `edge::answer` hands the request back itself when the head cannot go out.
        Some(key) if response.extensions().get::<edge::Answered>().is_none() => {
            public.handed_back(key.clone());
            let (parts, body) = response.into_parts();
            let body = HandedBack {
                body,
                renew: Some((public, key)),
            };
            Response::from_parts(parts, Body::new(body))
        }
        _ => response,
    }
}

/// The original's body for a request handed back with a cache key: when it has ended (or the
/// client is gone), the key is delegated again, from after the original stored its answer.
/// Frames, the end and the size pass as they are.
struct HandedBack {
    body: Body,
    renew: Option<(Arc<PublicData>, Key)>,
}

impl Drop for HandedBack {
    fn drop(&mut self) {
        if let Some((public, key)) = self.renew.take() {
            public.handed_back(key);
        }
    }
}

impl hyper::body::Body for HandedBack {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}
