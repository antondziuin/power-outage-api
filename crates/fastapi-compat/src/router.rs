//! Starlette 1.0.0's `Router.app` (`starlette/routing.py:666-711`) over the app's route table.
//!
//! For each route in order: `Route.matches` runs the compiled path regex on the route path
//! (`scope["path"]` with an empty `root_path`, as uvicorn decodes it). A FULL match (the route's
//! method) is taken at once; the first PARTIAL match (the path matches, the method does not) is
//! kept. With no FULL match the PARTIAL route answers 405 with `Allow` = its own methods
//! (COVERAGE quirk 11: only the first partially matching route counts, so `PUT
//! /api/admin/proxy/pool` gets `Allow: GET`). FastAPI's `APIRoute` does not add HEAD to a GET
//! route, so HEAD is always a partial match (ADR-016). Without any match, `redirect_slashes`
//! tries the path with its trailing slashes stripped (or one slash added) against every route,
//! any method, and answers 307 with the absolute URL of that path; otherwise the router's 404.
//!
//! Every path of the table is literal segments and `{name}` segments, compiled by Starlette to
//! `[^/]+` (the `str` convertor); `re.match` with `$` also matches before one final newline.
//! Both answers come from FastAPI's `http_exception_handler` (`{"detail": ...}`), the 307 from
//! `RedirectResponse`.

use starlette_compat::response::{http_exception, response};
use starlette_compat::{NotLatin1, Response};

use crate::table::ROUTES;

/// The `APIRoute` subclass of a route: its handler wrapper decides the headers and bodies of
/// its errors (F3/F4), and `BoundedBootstrap` the order of authentication and body reading
/// ([`crate::body::bounded_bootstrap`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteClass {
    /// `fastapi.routing.APIRoute`.
    Api,
    /// `app.client_api.PrivateRoute`.
    Private,
    /// `app.proxy._ProxyAdminRoute`.
    ProxyAdmin,
    /// `BoundedBootstrapRoute` of app/subscription_bootstrap.py (a `PrivateRoute`).
    BoundedBootstrap,
}

/// The route's body parameter (every route has at most one, never embedded).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyParam {
    None,
    /// `body: Model`: an empty or `null` body is `missing` at `["body"]`.
    Required,
    /// `body: Model | None = None`: an empty or `null` body is `None`.
    Optional,
}

/// One route of `app.routes`: its only method, its path template, the endpoint's name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Route {
    pub method: &'static str,
    pub path: &'static str,
    pub name: &'static str,
    pub class: RouteClass,
    pub body: BodyParam,
}

impl Route {
    pub const fn new(
        method: &'static str,
        path: &'static str,
        name: &'static str,
        class: RouteClass,
        body: BodyParam,
    ) -> Route {
        Route {
            method,
            path,
            name,
            class,
            body,
        }
    }

    /// The names of the path parameters, in path order.
    pub fn param_names(&self) -> Vec<&'static str> {
        segments(self.path)
            .into_iter()
            .filter_map(|segment| match segment {
                Segment::Param(name) => Some(name),
                Segment::Literal(_) => None,
            })
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Segment {
    Literal(&'static str),
    Param(&'static str),
}

/// The segments of a path template. A `{name}` must be a whole segment (every route of the
/// table is; `tests/router.rs` checks Starlette's own regex of each).
fn segments(path: &'static str) -> Vec<Segment> {
    path.split('/')
        .map(
            |part| match part.strip_prefix('{').and_then(|p| p.strip_suffix('}')) {
                Some(name) => Segment::Param(name),
                None => Segment::Literal(part),
            },
        )
        .collect()
}

/// Path parameters in path order (`request.path_params`).
pub type Params = Vec<(&'static str, String)>;

fn match_exact(pattern: &[Segment], path: &str) -> Option<Params> {
    let mut parts = path.split('/');
    let mut params = Vec::new();
    for segment in pattern {
        let part = parts.next()?;
        match segment {
            Segment::Literal(literal) if *literal == part => {}
            Segment::Param(name) if !part.is_empty() => params.push((*name, part.to_string())),
            _ => return None,
        }
    }
    parts.next().is_none().then_some(params)
}

/// `path_regex.match(path)`: the whole path, or (`$` before a final newline) the path without
/// its last `\n`. A parameter ending the template takes the newline itself (`[^/]+` is
/// greedy and is tried first).
fn matches(pattern: &[Segment], path: &str) -> Option<Params> {
    match_exact(pattern, path).or_else(|| match_exact(pattern, path.strip_suffix('\n')?))
}

/// What `Router.app` does with a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolution {
    /// A FULL match: the route at `index` of the table, and its path parameters.
    Found { index: usize, params: Params },
    /// The first PARTIAL match answers 405 with `Allow: <its method>`.
    MethodNotAllowed { index: usize, allow: &'static str },
    /// `redirect_slashes`: a route matches `path` (the scope's path with the slashes changed).
    Redirect { path: String },
    /// The router's 404.
    NotFound,
}

/// The route table, compiled.
pub struct Router {
    routes: &'static [Route],
    patterns: Vec<Vec<Segment>>,
}

impl Router {
    pub fn new(routes: &'static [Route]) -> Router {
        Router {
            routes,
            patterns: routes.iter().map(|route| segments(route.path)).collect(),
        }
    }

    /// The router of `app.main.app` ([`ROUTES`]).
    pub fn app() -> Router {
        Router::new(ROUTES)
    }

    pub fn routes(&self) -> &'static [Route] {
        self.routes
    }

    /// `Router.app` for an HTTP request: `method` as the scope holds it (exact, so `get` is not
    /// `GET`), `path` the route path (`scope["path"]`, percent-decoded).
    pub fn resolve(&self, method: &str, path: &str) -> Resolution {
        let mut partial = None;
        for (index, (route, pattern)) in self.routes.iter().zip(&self.patterns).enumerate() {
            if let Some(params) = matches(pattern, path) {
                if route.method == method {
                    return Resolution::Found { index, params };
                }
                partial.get_or_insert(Resolution::MethodNotAllowed {
                    index,
                    allow: route.method,
                });
            }
        }
        if let Some(partial) = partial {
            return partial;
        }
        if path != "/" {
            let redirect = match path.strip_suffix('/') {
                Some(_) => path.trim_end_matches('/').to_string(),
                None => format!("{path}/"),
            };
            if self
                .patterns
                .iter()
                .any(|p| matches(p, &redirect).is_some())
            {
                return Resolution::Redirect { path: redirect };
            }
        }
        Resolution::NotFound
    }

    /// [`Router::resolve`] with the router's own answers built: the route to call, or the
    /// response of the 405, the 307 or the 404.
    pub fn answer(&self, head: &Head<'_>) -> Answer {
        match self.resolve(head.method, head.path) {
            Resolution::Found { index, params } => Answer::Route { index, params },
            Resolution::MethodNotAllowed { allow, .. } => {
                Answer::Response(method_not_allowed(allow))
            }
            Resolution::NotFound => Answer::Response(not_found()),
            Resolution::Redirect { path } => match redirect_url(head, &path) {
                // INFALLIBLE: `quote` leaves only ASCII.
                Ok(url) => Answer::Response(redirect(&url).expect("an ASCII Location")),
                Err(QueryNotUtf8) => Answer::QueryNotUtf8,
            },
        }
    }
}

/// What the router needs of a request to answer it.
#[derive(Clone, Copy, Debug)]
pub struct Head<'a> {
    pub method: &'a str,
    /// `scope["path"]` (percent-decoded; `root_path` is empty in every deployment).
    pub path: &'a str,
    /// `scope["query_string"]`, raw.
    pub query: &'a [u8],
    /// `scope["scheme"]` (`http`, or `https` from a trusted `X-Forwarded-Proto`).
    pub scheme: &'a str,
    /// `scope["headers"]` in order.
    pub headers: &'a [(Vec<u8>, Vec<u8>)],
    /// `scope["server"]`: the listening address, used when there is no `Host` field.
    pub server: Option<(&'a str, u16)>,
}

/// The router's decision with its response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// Call the route at `index` of the table with these path parameters.
    Route { index: usize, params: Params },
    /// The 405, 307 or 404.
    Response(Response),
    /// The 307's `query_string.decode()` raised `UnicodeDecodeError`: the app's exception
    /// handler answers (a 500).
    QueryNotUtf8,
}

/// `query_string.decode()` (strict UTF-8) failed while the 307's URL was built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueryNotUtf8;

/// The `safe` characters `RedirectResponse` gives `urllib.parse.quote`.
pub const LOCATION_SAFE: &str = ":/%#?=@[]!$&'()*+,;";

/// `urllib.parse.quote(text, safe)`: the UTF-8 bytes, each byte outside `A-Za-z0-9_.-~` and
/// the ASCII characters of `safe` as `%XX` (upper-case hex).
pub fn quote(text: &str, safe: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for &byte in text.as_bytes() {
        if byte.is_ascii_alphanumeric()
            || b"_.-~".contains(&byte)
            || safe.as_bytes().contains(&byte)
        {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `str(URL(scope=redirect_scope))` quoted as `RedirectResponse` quotes it, for the redirect
/// path `path`: `scheme://<first Host field, latin-1>`, else `scheme://host[:port]` of the
/// server (the port left out when it is the scheme's default), else the path alone; then
/// `?` and the query decoded as UTF-8.
pub fn redirect_url(head: &Head<'_>, path: &str) -> Result<String, QueryNotUtf8> {
    let host = head
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(b"host"))
        .map(|(_, value)| starlette_compat::headers::from_latin1(value));
    let scheme = head.scheme;
    let mut url = match (host, head.server) {
        (Some(host), _) => format!("{scheme}://{host}{path}"),
        (None, None) => path.to_string(),
        (None, Some((host, port))) => {
            let default = match scheme {
                "http" | "ws" => Some(80),
                "https" | "wss" => Some(443),
                _ => None,
            };
            if default == Some(port) {
                format!("{scheme}://{host}{path}")
            } else {
                format!("{scheme}://{host}:{port}{path}")
            }
        }
    };
    if !head.query.is_empty() {
        url.push('?');
        url.push_str(std::str::from_utf8(head.query).map_err(|_| QueryNotUtf8)?);
    }
    Ok(quote(&url, LOCATION_SAFE))
}

/// `RedirectResponse(url)`: 307, `content-length: 0`, then `location`.
pub fn redirect(url: &str) -> Result<Response, NotLatin1> {
    let mut answer = response(307, Vec::new(), &[], None)?;
    answer
        .headers
        .set(b"location", starlette_compat::headers::latin1(url)?);
    Ok(answer)
}

/// The router's 404: `HTTPException(404)` through FastAPI's handler.
pub fn not_found() -> Response {
    // INFALLIBLE: no header.
    http_exception(404, "Not Found", &[]).expect("no header")
}

/// The 405 of a partial match: `HTTPException(405, headers={"Allow": allow})`.
pub fn method_not_allowed(allow: &'static str) -> Response {
    // INFALLIBLE: the table's methods are ASCII.
    http_exception(405, "Method Not Allowed", &[("Allow", allow)]).expect("an ASCII method")
}
