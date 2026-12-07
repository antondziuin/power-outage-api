//! The edge: what stands in front of every route and finishes every Rust answer (ADR-028,
//! rust/notes/p3-plan.md section 2 with its review notes).
//!
//! * [`guard`] (E1) sees every request. It sends to the original every request a Rust route
//!   could not answer exactly as the original would ([`rules`]); the rest reach the router,
//!   whose fallback is the original as well.
//! * [`finish`] (E2) adds the security headers, `date` and the reason phrase to Rust answers
//!   only. The original's answers pass unchanged (ADR-025).
//! * [`Clock`] (E3): `POWER_TEST_NOW`, read once (ADR-020).
//! * [`to_original`] (E4): a glue hands a request back to the original after looking at it
//!   (any I/O error, a file that changed while it was read, a file over [`MAX_FILE`], several
//!   ranges, a Telegram page that is not UTF-8). The original then makes its own attempt,
//!   which is the closest faithful outcome.
//! * [`Startup`] and [`Context`] (E5): `POWER_ORIGINAL_ROOT`, the original's settings (the MCP
//!   host, the Telegram bot name), the icon snapshot and, for the public data routes of slice 4
//!   and the admin data routes of slice 5, the source catalogue, read-only connections to the
//!   original's database and the public response cache. Without them every request goes to the
//!   original.
//! * [`gate`] (E6-E9 of slice 3): the exact Host check, the client behind the door, the public
//!   limiter, the admin gate with the bearer lockout, the refusals and their bodies, the
//!   lockout's log lines. It runs in front of every request unless its switch
//!   `RUST_ANYTHING_UNIT_ADMIN_GATE=original` is set or it could not start; then the guard is
//!   the one of slices 1 and 2 and the routes that need the gate go to the original.
//!
//! This module survives `app lift`; the calls of `original::proxy` here go with the lift.

mod applog;
mod clock;
mod finish;
mod gate;
mod host;
mod rules;
mod tally;
mod target;

use std::convert::Infallible;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};

use admin_address_data_rs::port::api::AdminAddressData;
use admin_auth_rs::port::api::Decision;
use admin_data_rs::port::api::AdminData;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::Response;
use hyper::body::Frame;
use public_data_rs::port::api::PublicData;
use static_pages_rs::port::api::IconFiles;

pub use applog::INFO;
pub use clock::{Clock, TEST_NOW};
pub use finish::Answered;
pub use gate::{Gate, Gated, drain, forwarded_for_peer, peer_ip};
pub use host::request_host;
pub use tally::Tally;
pub use target::Scope;

use crate::log::log;
use crate::original::{self, Original};
use crate::units;

/// Primary environment variable pointing to the folder that holds `web/`.
pub const WEB_ROOT: &str = "POWER_WEB_ROOT";

/// Fallback alias for [`WEB_ROOT`] kept for backward compatibility.
pub const ORIGINAL_ROOT: &str = "POWER_ORIGINAL_ROOT";

/// The largest file a glue reads into memory for one answer. The files of `web/` are tens of
/// kilobytes (`styles.css` 44 KB); a larger one goes to the original, which streams it in
/// chunks. With tokio's 512 blocking threads this bounds what the reads can hold at once.
pub const MAX_FILE: u64 = 1024 * 1024;

/// What the edge knows once the original is up.
#[derive(Debug)]
pub struct Context {
    /// `<root>/web` (`WEB_DIR`, `app/main.py:247`).
    pub web: PathBuf,
    /// `Settings.mcp_host` (config-rs): requests for it stay with the original.
    pub mcp_host: String,
    /// `Settings.telegram_bot_username` (config-rs): the bot name the Telegram page shows.
    pub telegram_bot_username: String,
    /// `ICON_FILES`. `None` when the snapshot taken before the original started differs from
    /// the one taken after it accepted: the original's own snapshot, taken in between, is then
    /// unknown, and every icon request goes to the original.
    pub icons: Option<IconFiles>,
    pub clock: Clock,
    /// The admin gate; `None` when it cannot start (see [`Startup::finish`]): then the guard
    /// works as in slices 1 and 2.
    pub gate: Option<Gate>,
    /// The public data routes of slice 4 (`public-data-rs`); `None` when the source catalogue
    /// changed while the original started or the database cannot be opened: then the original
    /// answers them.
    pub public_data: Option<Arc<PublicData>>,
    /// The admin data routes of slice 5 (`admin-data-rs`), behind the admin gate; `None` as for
    /// [`Context::public_data`]: then the original answers them.
    pub admin_data: Option<Arc<AdminData>>,
    /// The admin address data routes of P5 slice S1 (`admin-address-data-rs`), behind the admin
    /// gate, over read-only address stores; `None` as for [`Context::public_data`]: then the
    /// original answers them.
    pub admin_address_data: Option<Arc<AdminAddressData>>,
    /// What the edge did, for the operator's log.
    pub tally: Tally,
}

/// The state of [`guard`].
#[derive(Clone)]
struct Guard {
    original: Original,
    context: Option<Arc<Context>>,
}

/// What [`guard`] puts into the extensions of a request it lets through to a Rust route. The
/// glue's own signature (`handle(route, params, req)`, written by `app wire`) has no state.
#[derive(Clone)]
pub struct Admitted {
    pub original: Original,
    pub context: Arc<Context>,
}

/// The router of the door: the wired units behind [`guard`], the original as the fallback.
///
/// The guard wraps the whole router of the units, not each route (`Router::layer` would put it
/// inside every route's `MethodRouter`). A `MethodRouter` adds `allow: GET,HEAD` to any answer
/// to another method that has no `Allow` field, also to the original's (a 401 for `POST /`)
/// and to the gate's own refusals. Outside it, the guard hands every request that is not a
/// plain GET to the original, or answers it, before a `MethodRouter` sees it.
pub fn app(original: Original, context: Option<Arc<Context>>) -> Router {
    let state = Guard {
        original: original.clone(),
        context,
    };
    Router::new()
        .fallback_service(units::router().with_state(original))
        .layer(middleware::from_fn_with_state(state, guard))
}

/// E1 and E2: the admin gate and admission in front of every route, finishing behind it.
async fn guard(State(guard): State<Guard>, mut request: Request, next: Next) -> Response {
    let Some(context) = guard.context else {
        return original::proxy(State(guard.original), request).await;
    };
    // uvicorn's date of this answer; a clock `formatdate` cannot take leaves it to Python.
    let Ok(date) = context.clock.date() else {
        return original::proxy(State(guard.original), request).await;
    };
    let gate = context.gate.as_ref().filter(|_| !gate::switched_off());
    // A logout the original answers revokes its session in Rust too (`Gate::logged_out`).
    let mut logout = None;
    let admission = match gate {
        Some(gate) => match gate.screen(&request, &context.mcp_host) {
            gate::Screen::Original => {
                context.tally.left_by_gate();
                return original::proxy(State(guard.original), request).await;
            }
            gate::Screen::Answer(answer) => {
                context.tally.gate_answered();
                return refuse(request, answer, &date).await;
            }
            gate::Screen::Pass(gated) => {
                if gated.head.method == "POST" && gated.head.route_path() == gate::LOGOUT {
                    logout = Some(Arc::clone(&gated.head));
                }
                request.extensions_mut().insert(gated);
                rules::admit_checked(&request)
            }
        },
        None => rules::admit(&request, &context.mcp_host),
    };
    // Core mode (routes plan slice E1): no original to leave a refused request to. Behind the
    // gate, `BodyLimitMiddleware` and the router answer as the original's do, and a route they
    // find goes to the units with the body read (`crate::core::front::route`).
    let admission = if gate.is_some() && crate::core::of(&request).is_some() {
        match crate::core::front::route(request).await {
            Ok(routed) => {
                request = routed;
                Ok(())
            }
            Err(answer) => return finish::finish(*answer, &date),
        }
    } else {
        admission
    };
    if let Err(refusal) = admission {
        context.tally.refused(refusal);
        let response = original::proxy(State(guard.original), request).await;
        if let (Some(gate), Some(head)) = (gate, logout)
            && response.status().is_success()
        {
            gate.logged_out(&head);
        }
        return response;
    }
    request.extensions_mut().insert(Admitted {
        original: guard.original,
        context: Arc::clone(&context),
    });
    let response = next.run(request).await;
    if response.extensions().get::<Answered>().is_some() {
        context.tally.answered();
    }
    finish::finish(response, &date)
}

/// What the guard admitted; `None` only for a request that did not pass it.
pub fn admitted(request: &Request) -> Option<&Admitted> {
    request.extensions().get::<Admitted>()
}

/// What the admin gate decided; `None` when the gate is off (its switch, or it could not
/// start): a route that needs the gate then hands the request to the original.
pub fn gated(request: &Request) -> Option<&Gated> {
    request.extensions().get::<Gated>()
}

/// An answer of the gate itself (a refusal or the limiter's 429): the body is read first (D6),
/// then the answer is finished as a Rust route's. In core mode the answer goes out at once and
/// the body is read after it, as the original's gate answers without reading the body
/// (`crate::core::front::read_after`; no `100 Continue` goes out).
async fn refuse(request: Request, answer: gate::Answer, date: &str) -> Response {
    if crate::core::of(&request).is_some() {
        let (parts, body) = request.into_parts();
        let Some(response) = mark(answer.response, answer.route_path) else {
            return not_admitted();
        };
        let response = finish::finish(response, date);
        return crate::core::front::read_after(
            response,
            &parts.method,
            &parts.headers,
            body,
            answer.body_limit,
        );
    }
    let within = if crate::core::front::expects_continue(request.headers()) {
        gate::CONTINUE_DRAIN_TIME
    } else {
        gate::DRAIN_TIME
    };
    gate::drain_within(request.into_body(), answer.body_limit, within).await;
    match mark(answer.response, answer.route_path) {
        Some(response) => finish::finish(response, date),
        None => not_admitted(),
    }
}

/// The path Starlette routes (`scope["path"]`): the target before `?`, percent-decoded. The
/// guard only admits targets whose path decodes cleanly. In core mode it is the path uvicorn
/// gave the request (`crate::core::front::CoreScope`), whatever form its target had.
pub fn route_path(request: &Request) -> Option<String> {
    if let Some(scope) = request.extensions().get::<crate::core::front::CoreScope>() {
        return Some(scope.path.clone());
    }
    starlette_compat::uvicorn::decode_path(request.uri().path().as_bytes())
}

/// The scope uvicorn's httptools protocol makes of the request line ([`target::scope`], as the
/// admin gate reads it); `None` where uvicorn answers `400 Invalid HTTP request received.`
/// itself.
pub fn scope(request: &Request) -> Option<Scope> {
    target::scope(
        request.method().as_str(),
        request.uri().to_string().as_bytes(),
    )
}

/// [`target::scope`] of a raw request line's method and target (core mode's screen of a
/// connection's first request head, `crate::core::wire`).
pub fn target_scope(method: &str, target: &[u8]) -> Option<Scope> {
    target::scope(method, target)
}

/// `scope["scheme"]` as uvicorn's proxy headers make it when the TCP peer is trusted.
pub fn scheme(request: &Request) -> String {
    gate::forwarded_for_peer(request.headers(), gate::peer_ip(request.extensions())).1
}

/// E4: hands the request to the original, which answers it as if the door had not looked.
pub async fn to_original(request: Request) -> Response {
    // Nothing borrowed from the request may live across the await: a body is not `Sync`.
    let original = admitted(&request).map(|admitted| {
        admitted.context.tally.handed_back();
        admitted.original.clone()
    });
    match original {
        Some(original) => original::proxy(State(original), request).await,
        // Core mode has no original: the hand-back is a route not ported (ADR-033 D13).
        None if crate::core::of(&request).is_some() => crate::core::unproxied(request).await,
        None => not_admitted(),
    }
}

/// A Rust answer: `response` as Starlette built it, for `route_path`. [`guard`] finishes it.
/// A head that cannot go out in its order goes to the original instead.
///
/// For a request the admin gate admitted to a private path, `private_send` comes first
/// (`app/admin.py:540-551`): `cache-control: private, no-store` and `FRAME_DENY` set in place
/// (`no-cache, no-transform` added for an event stream); the security headers follow in
/// [`guard`], as `SecurityHeaders` is outside `AdminGate`.
pub async fn answer(
    request: Request,
    mut response: starlette_compat::Response,
    route_path: String,
) -> Response {
    if gated(&request).is_some_and(|gated| matches!(gated.decision, Decision::Admitted(_))) {
        admin_auth_rs::port::api::private_headers(&mut response.headers);
    }
    match mark(response, route_path) {
        Some(answer) => answer,
        None => to_original(request).await,
    }
}

/// [`answer`] for a streamed answer of core mode (the SSE routes of slice R9): `head` as
/// Starlette built it (`private_send` applied for an admitted private path, as above), `body`
/// the stream, which hyper writes chunked.
pub async fn answer_stream(
    request: Request,
    mut head: starlette_compat::RawHeaders,
    body: Body,
    route_path: String,
) -> Response {
    if gated(&request).is_some_and(|gated| matches!(gated.decision, Decision::Admitted(_))) {
        admin_auth_rs::port::api::private_headers(&mut head);
    }
    let Some(fields) = finish::convertible(&head) else {
        return to_original(request).await;
    };
    let mut answer = Response::new(body);
    answer
        .extensions_mut()
        .insert(Answered { route_path, fields });
    answer
}

/// [`mark`] for core mode (`crate::core`), whose own guard finishes the answer with
/// [`finish_answer`].
pub fn marked(response: starlette_compat::Response, route_path: String) -> Option<Response> {
    mark(response, route_path)
}

/// [`finish::finish`] for core mode's guard: a response marked [`Answered`] gets `date`, its
/// fields, the security headers and the reason phrase; any other response is returned as it is.
pub fn finish_answer(response: Response, date: &str) -> Response {
    finish::finish(response, date)
}

/// `response` as an axum response marked [`Answered`], which [`finish::finish`] completes;
/// `None` for a head that cannot go out in its order or a status hyper cannot write.
fn mark(response: starlette_compat::Response, route_path: String) -> Option<Response> {
    let fields = finish::convertible(&response.headers)?;
    let status = StatusCode::from_u16(response.status).ok()?;
    let mut answer = Response::new(Body::new(Unsized(Some(Bytes::from(response.body)))));
    *answer.status_mut() = status;
    answer
        .extensions_mut()
        .insert(Answered { route_path, fields });
    Some(answer)
}

/// A glue reached without the guard, or an answer of the gate whose head cannot go out: a bug
/// of the door.
fn not_admitted() -> Response {
    log!("edge: a Rust answer could not be made (a bug of the door)");
    let mut response = Response::new(Body::from("front door: internal error\n"));
    *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
    response
}

/// The body of a Rust answer. Like the original's bodies, which the proxy relays without a size
/// of their own (`original::Streamed`), it does not report its length, so hyper writes the
/// `content-length` field where Starlette put it. A body that reports itself empty makes hyper
/// drop that field and append `content-length: 0` at the end of the head (a 416 answer).
struct Unsized(Option<Bytes>);

impl hyper::body::Body for Unsized {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut TaskContext<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let bytes = self.0.take().filter(|bytes| !bytes.is_empty());
        Poll::Ready(bytes.map(|bytes| Ok(Frame::data(bytes))))
    }
}
