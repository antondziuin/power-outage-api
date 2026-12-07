//! The middleware order of app/main.py:197-212 (routes plan section 4 item 7): the crate
//! documentation's table, as data.

/// The original's own middlewares, outermost first (`app.user_middleware`).
pub const LAYERS: [&str; 7] = [
    "SecurityHeaders",
    "McpGateway",
    "RequestSecurity",
    "AdminGate",
    "BodyLimitMiddleware",
    "PublicResponseCache",
    "IntegrationCompression",
];

/// Starlette's own outermost layer, outside [`LAYERS`]: unhandled exceptions become the 500.
pub const OUTERMOST: &str = "ServerErrorMiddleware";

/// Starlette's own innermost layer, inside [`LAYERS`]: `HTTPException` and the registered
/// handlers (the 422s) become answers here.
pub const INNERMOST: &str = "ExceptionMiddleware";

/// The whole stack outermost first, as Starlette's `build_middleware_stack` makes it.
pub fn stack() -> Vec<&'static str> {
    let mut stack = vec![OUTERMOST];
    stack.extend(LAYERS);
    stack.push(INNERMOST);
    stack
}
