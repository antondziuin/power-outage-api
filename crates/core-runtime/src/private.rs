//! `PrivateRoute` of app/client_api.py:28-43: what a private route's answers carry.
//!
//! - An answer of the handler gets `response.headers.update(PRIVATE_HEADERS)`: each name is set
//!   as `MutableHeaders.__setitem__` sets it (the first field of that name takes the value in
//!   place, later ones go; a new name goes at the end).
//! - An `HTTPException` the handler (or a dependency, or the body reader) raises gets
//!   `exc.headers = {**(exc.headers or {}), **PRIVATE_HEADERS}` and is answered by FastAPI's
//!   handler, so the private headers come before `content-length` and `content-type`.
//! - A `RequestValidationError` becomes `JSONResponse({"detail": "Некоректні поля запиту"},
//!   422, headers=PRIVATE_HEADERS)`: submitted fields are not echoed.
//! - Any other exception passes through to the 500 handler, without the headers.
//!
//! [`private_route`] does this on starlette-compat answers; [`PrivateRouteLayer`] does the
//! first case on `http` answers and leaves an answer marked [`Done`] as it is.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use fastapi_compat::RouteClass;
use fastapi_compat::errors::{HttpException, Unhandled, exception_answer, private_invalid};
use http::header::{CACHE_CONTROL, PRAGMA};
use http::{HeaderValue, Request, Response as HttpResponse};
use starlette_compat::response::Response;
use tower_layer::Layer;
use tower_service::Service;

/// `PRIVATE_HEADERS` (fastapi-compat's, the one copy of the dict).
pub use fastapi_compat::body::PRIVATE_HEADERS;
/// The detail of the 422 that replaces a validation error (fastapi-compat's).
pub use fastapi_compat::errors::PRIVATE_INVALID as INVALID_FIELDS;

/// How a private route's handler ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// It returned this answer.
    Answer(Response),
    /// It raised `HTTPException(status, detail, headers)` with a string detail; `headers` in
    /// the dict's order, `None` for no headers.
    HttpException {
        status: u16,
        detail: String,
        headers: Option<Vec<(String, String)>>,
    },
    /// It raised `RequestValidationError`.
    RequestValidation,
}

/// `response.headers.update(PRIVATE_HEADERS)`.
pub fn update(response: &mut Response) {
    for (name, value) in PRIVATE_HEADERS {
        response.headers.set(name, value);
    }
}

/// `{**(headers or {}), **PRIVATE_HEADERS}`: a key already there (same case) keeps its place
/// and takes the private value; the others are appended in order. The merge is
/// fastapi-compat's (`HttpException::merge_headers`).
pub fn merged_headers(headers: Option<&[(String, String)]>) -> Vec<(String, String)> {
    let mut exception = HttpException::text(500, "");
    exception.headers = headers.unwrap_or_default().to_vec();
    exception.merge_headers(&PRIVATE_HEADERS);
    exception.headers
}

/// The 422 that replaces a validation error (fastapi-compat's `private_invalid`).
pub fn request_validation() -> Response {
    private_invalid()
}

/// The answer the route gives for `outcome`: an `HTTPException` goes through fastapi-compat's
/// `exception_answer` for a `PrivateRoute`, which merges the headers and runs FastAPI's
/// handler; a header value that is not latin-1 is the `UnicodeEncodeError` that handler raises.
pub fn private_route(outcome: Outcome) -> Result<Response, Unhandled> {
    match outcome {
        Outcome::Answer(mut response) => {
            update(&mut response);
            Ok(response)
        }
        Outcome::HttpException {
            status,
            detail,
            headers,
        } => {
            let mut exception = HttpException::text(status, &detail);
            exception.headers = headers.unwrap_or_default();
            exception_answer(RouteClass::Private, exception)
        }
        Outcome::RequestValidation => Ok(request_validation()),
    }
}

/// Marks an `http` answer whose private headers are already in place (an `HTTPException` or
/// the 422 made by the functions above): [`PrivateRouteLayer`] leaves it alone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Done;

/// `response.headers.update(PRIVATE_HEADERS)` on an `http` answer. `HeaderMap::insert` keeps
/// the place of a name already present and drops its other values, as `__setitem__` does.
pub fn update_http<B>(response: &mut HttpResponse<B>) {
    if response.extensions().get::<Done>().is_some() {
        return;
    }
    let headers = response.headers_mut();
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static(PRIVATE_HEADERS[0].1),
    );
    headers.insert(PRAGMA, HeaderValue::from_static(PRIVATE_HEADERS[1].1));
}

/// The route class as a tower layer around one route's service.
#[derive(Clone, Copy, Debug, Default)]
pub struct PrivateRouteLayer;

impl<S> Layer<S> for PrivateRouteLayer {
    type Service = PrivateRouteService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        PrivateRouteService { inner }
    }
}

/// The service [`PrivateRouteLayer`] makes.
#[derive(Clone, Debug)]
pub struct PrivateRouteService<S> {
    inner: S,
}

impl<S, ReqBody, ResBody> Service<Request<ReqBody>> for PrivateRouteService<S>
where
    S: Service<Request<ReqBody>, Response = HttpResponse<ResBody>>,
    S::Future: Send + 'static,
{
    type Response = HttpResponse<ResBody>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, S::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request<ReqBody>) -> Self::Future {
        let answer = self.inner.call(request);
        Box::pin(async move {
            let mut response = answer.await?;
            update_http(&mut response);
            Ok(response)
        })
    }
}
