//! HTTP route parsing — the explicit, auditable path → handler mapping.
//!
//! | path                                 | method   | route        |
//! |--------------------------------------|----------|--------------|
//! | `/healthz`                           | `GET`    | [`Route::Health`] |
//! | `/metrics`                           | `GET`    | [`Route::Metrics`] |
//! | `/api/v1/functions`                  | `GET`    | [`Route::List`] |
//! | `/api/v1/functions/{func_id}`        | `POST`   | [`Route::Invoke`] |
//! | `/api/v1/functions/{func_id}`        | `PUT`    | [`Route::Upload`] |
//! | `/api/v1/functions/{func_id}`        | `DELETE` | [`Route::Delete`] |
//!
//! Anything else is a routing error (`404 not_found`, or `400 bad_request`
//! for a malformed/unsafe function id).

use edgewasm_core::types::FunctionId;
use http::Method;

/// Prefix of the function management/invocation surface.
pub const FUNCTIONS_PREFIX: &str = "/api/v1/functions";

/// A parsed request destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// Execute the named function with the request body as stdin.
    Invoke(FunctionId),
    /// Replace the named function with the request body (wasm bytecode).
    Upload(FunctionId),
    /// Unload the named function (memory LRU + on-disk artifacts).
    Delete(FunctionId),
    /// List deployed functions.
    List,
    /// Prometheus text exposition.
    Metrics,
    /// Liveness probe.
    Health,
}

/// A request that does not map to any route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteError {
    /// Unknown path or method combination.
    NotFound,
    /// Well-formed route shape but a malformed/unsafe function id.
    BadRequest,
}

impl RouteError {
    /// Stable machine-readable code for JSON envelopes.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::BadRequest => "bad_request",
        }
    }

    /// Suggested HTTP status.
    #[must_use]
    pub fn http_status(self) -> u16 {
        match self {
            Self::NotFound => 404,
            Self::BadRequest => 400,
        }
    }
}

/// True when `id` is safe to use as a filesystem component.
///
/// Function ids map 1:1 onto `<id>.wasm` filenames and artifact names, so the
/// charset is deliberately restricted to `[A-Za-z0-9._-]` and path traversal
/// (`..`, `/`, `\`) is impossible. Never URL-decode before this check — an
/// encoded separator is still rejected here.
#[must_use]
pub fn is_valid_func_id(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && id != ".."
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Map an HTTP request target to a [`Route`].
///
/// # Errors
///
/// Returns [`RouteError::NotFound`] for unknown paths/methods and
/// [`RouteError::BadRequest`] for a malformed function id.
pub fn route(method: &Method, path: &str) -> Result<Route, RouteError> {
    let path = path.trim_end_matches('/');
    match path {
        "/healthz" if *method == Method::GET => return Ok(Route::Health),
        "/metrics" if *method == Method::GET => return Ok(Route::Metrics),
        FUNCTIONS_PREFIX if *method == Method::GET => return Ok(Route::List),
        _ => {}
    }

    if let Some(rest) = path.strip_prefix(FUNCTIONS_PREFIX) {
        let id = rest.trim_start_matches('/');
        if !is_valid_func_id(id) {
            return Err(RouteError::BadRequest);
        }
        let func_id = FunctionId::from(id.to_owned());
        return match *method {
            Method::POST => Ok(Route::Invoke(func_id)),
            Method::PUT => Ok(Route::Upload(func_id)),
            Method::DELETE => Ok(Route::Delete(func_id)),
            _ => Err(RouteError::NotFound),
        };
    }

    Err(RouteError::NotFound)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn post(path: &str) -> Result<Route, RouteError> {
        route(&Method::POST, path)
    }

    #[test]
    fn invoke_upload_delete_parse() {
        assert_eq!(
            post("/api/v1/functions/echo"),
            Ok(Route::Invoke(FunctionId::from("echo")))
        );
        assert_eq!(
            route(&Method::PUT, "/api/v1/functions/echo"),
            Ok(Route::Upload(FunctionId::from("echo")))
        );
        assert_eq!(
            route(&Method::DELETE, "/api/v1/functions/echo"),
            Ok(Route::Delete(FunctionId::from("echo")))
        );
    }

    #[test]
    fn static_routes_parse() {
        assert_eq!(route(&Method::GET, "/healthz"), Ok(Route::Health));
        assert_eq!(route(&Method::GET, "/metrics"), Ok(Route::Metrics));
        assert_eq!(route(&Method::GET, "/api/v1/functions"), Ok(Route::List));
        // trailing slash tolerated
        assert_eq!(route(&Method::GET, "/api/v1/functions/"), Ok(Route::List));
    }

    #[test]
    fn unknown_paths_are_not_found() {
        assert_eq!(post("/"), Err(RouteError::NotFound));
        assert_eq!(post("/healthz"), Err(RouteError::NotFound));
        assert_eq!(
            route(&Method::GET, "/api/v1/functions/echo"),
            Err(RouteError::NotFound)
        );
        assert_eq!(route(&Method::PUT, "/metrics"), Err(RouteError::NotFound));
    }

    #[test]
    fn malformed_ids_are_bad_requests() {
        assert_eq!(post("/api/v1/functions/"), Err(RouteError::BadRequest));
        assert_eq!(post("/api/v1/functions/.."), Err(RouteError::BadRequest));
        // deeper nesting yields an id with an invalid separator → 400
        assert_eq!(
            post("/api/v1/functions/echo/invoke"),
            Err(RouteError::BadRequest)
        );
        assert_eq!(
            post("/api/v1/functions/..%2F.."),
            Err(RouteError::BadRequest)
        );
        assert_eq!(post("/api/v1/functions/a/b"), Err(RouteError::BadRequest));
    }

    #[test]
    fn func_id_charset_is_restricted() {
        assert!(is_valid_func_id("echo"));
        assert!(is_valid_func_id("json-processor"));
        assert!(is_valid_func_id("a_b.1"));
        assert!(!is_valid_func_id(""));
        assert!(!is_valid_func_id("."));
        assert!(!is_valid_func_id(".."));
        assert!(!is_valid_func_id("a/b"));
        assert!(!is_valid_func_id("a\\b"));
        assert!(!is_valid_func_id("a b"));
        assert!(!is_valid_func_id(&"x".repeat(129)));
    }
}
