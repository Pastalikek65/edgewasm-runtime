//! HTTP request handlers — the gateway's business logic.
//!
//! One entry point ([`dispatch`]) maps a parsed [`Route`] to a handler.
//! Invocations flow through the registry's compile-cache pipeline into the
//! sandbox; every outcome (success or failure) is recorded into the metrics
//! and surfaced as a JSON error envelope on failure (see
//! `docs/ARCHITECTURE.md` §Error & status mapping).

use crate::auth::{API_KEY_HEADER, AuthConfig, AuthError, KeyRole};
use crate::metrics::GatewayMetrics;
use crate::registry::FunctionRegistry;
use crate::router::{Route, RouteError};
use bytes::Bytes;
use edgewasm_core::types::{FunctionId, InvocationRequest};
use edgewasm_runtime::{LoadOutcome, Sandbox};
use http::{HeaderMap, HeaderValue};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::{Request, Response};
use prometheus::Encoder as _;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Shared gateway state handed to every request handler.
pub struct GatewayState {
    /// Function discovery + compile-cache pipeline.
    pub registry: FunctionRegistry,
    /// Per-invocation wasmtime sandbox.
    pub sandbox: Sandbox,
    /// HTTP + cache metrics.
    pub metrics: Arc<GatewayMetrics>,
    /// Upper bound on the accepted request body, in bytes.
    pub max_body_bytes: usize,
    /// API-key authentication + per-key rate limiting.
    pub auth: AuthConfig,
    /// Bounds concurrent in-flight invocations (backpressure → `503`).
    semaphore: Arc<Semaphore>,
}

impl GatewayState {
    /// Build the shared state.
    #[must_use]
    pub fn new(
        registry: FunctionRegistry,
        sandbox: Sandbox,
        metrics: Arc<GatewayMetrics>,
        max_body_bytes: usize,
        max_concurrent: usize,
        auth: AuthConfig,
    ) -> Self {
        Self {
            registry,
            sandbox,
            metrics,
            max_body_bytes,
            auth,
            semaphore: Arc::new(Semaphore::new(max_concurrent.max(1))),
        }
    }

    /// Try to reserve a concurrency slot for an invocation.
    fn permit(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.semaphore).try_acquire_owned().ok()
    }

    /// Enforce authentication, role, and rate limits for `route`.
    ///
    /// `/healthz` is always public (liveness probes). With auth disabled
    /// (no keys configured) every route is open. Otherwise the presented
    /// `X-API-Key` must match a configured key, the key's role must cover
    /// the route (management routes need `admin`), and the per-key rate
    /// budget must not be exhausted.
    async fn authorize(
        &self,
        route: &Route,
        key_header: Option<&HeaderValue>,
    ) -> Result<(), Box<Response<Full<bytes::Bytes>>>> {
        if matches!(route, Route::Health) || self.auth.disabled() {
            return Ok(());
        }

        let presented = key_header.and_then(|v| v.to_str().ok()).unwrap_or("");
        let principal = match self.auth.authenticate(presented) {
            Ok(p) => p,
            Err(AuthError::Missing) => {
                return Err(Box::new(error_envelope(
                    401,
                    "unauthorized",
                    format!("missing `{API_KEY_HEADER}` header"),
                )));
            }
            Err(AuthError::Invalid) => {
                return Err(Box::new(error_envelope(
                    401,
                    "unauthorized",
                    "invalid API key".to_owned(),
                )));
            }
        };

        let needs_admin = !matches!(route, Route::Invoke(_));
        if needs_admin && principal.role != KeyRole::Admin {
            return Err(Box::new(error_envelope(
                403,
                "forbidden",
                "this API key may only invoke functions".to_owned(),
            )));
        }

        match self.auth.allow(&principal).await {
            Ok(true) => Ok(()),
            Ok(false) => {
                self.metrics.rate_limited.inc();
                Err(Box::new(error_envelope(
                    429,
                    "rate_limited",
                    "per-key request rate limit exceeded; retry later".to_owned(),
                )))
            }
            Err(_) => Err(Box::new(error_envelope(
                503,
                "rate_limiter_unavailable",
                "rate limiter backend unavailable; retry later".to_owned(),
            ))),
        }
    }
}

/// JSON error envelope contract (see `docs/ARCHITECTURE.md` §11).
#[derive(Serialize)]
struct ErrorBody {
    code: &'static str,
    message: String,
}

/// JSON error envelope contract (see `docs/ARCHITECTURE.md` §11).
#[derive(Serialize)]
struct ErrorEnvelope {
    error: ErrorBody,
}

/// The single request entry point used by the hyper service.
#[must_use]
pub async fn dispatch(
    req: Request<Incoming>,
    state: Arc<GatewayState>,
) -> Response<Full<bytes::Bytes>> {
    let (parts, body) = req.into_parts();
    let route = match crate::router::route(&parts.method, parts.uri.path()) {
        Ok(route) => route,
        Err(e) => {
            state.metrics.record_request("routing", e.http_status());
            return route_error_response(e);
        }
    };

    // Authentication, role, and rate limits run before any body read or
    // sandbox work: unauthenticated callers never consume resources.
    if let Err(resp) = state
        .authorize(&route, parts.headers.get(API_KEY_HEADER))
        .await
    {
        state
            .metrics
            .record_request(route_label(&route), resp.status().as_u16());
        return *resp;
    }

    match route {
        Route::Metrics => handle_metrics(&state),
        Route::Health => handle_health(&state),
        Route::List => handle_list(&state),
        Route::Invoke(id) => handle_invoke(id, parts, body, state).await,
        Route::Upload(id) => handle_upload(id, body, state).await,
        Route::Delete(id) => handle_delete(&id, &state),
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// Execute a function: body → stdin, module stdout → response body.
async fn handle_invoke(
    id: FunctionId,
    parts: http::request::Parts,
    body: Incoming,
    state: Arc<GatewayState>,
) -> Response<Full<bytes::Bytes>> {
    // 1. bounded body read (slow clients never hold a concurrency slot)
    let Ok(body_bytes) = collect_bounded(body, state.max_body_bytes).await else {
        state.metrics.record_request("invoke", 413);
        return error_envelope(
            413,
            "payload_too_large",
            "request body exceeds the configured limit",
        );
    };

    // 2. backpressure: refuse when all sandbox slots are busy
    let Some(_permit) = state.permit() else {
        state.metrics.record_request("invoke", 503);
        return error_envelope(
            503,
            "sandboxes_busy",
            "too many concurrent invocations; retry later",
        );
    };

    // 3. resolve through the compile-cache pipeline (LRU → AOT → compile)
    let (compiled, outcome) = match state.registry.resolve(&id) {
        Ok(resolved) => resolved,
        Err(e) => return runtime_error_response(&state, "invoke", &e),
    };

    let cold_start = outcome == LoadOutcome::Cold;
    match outcome {
        LoadOutcome::Hot => state.metrics.cache_hits.inc(),
        LoadOutcome::Cold => state.metrics.cache_misses.inc(),
    }

    // 4. project the HTTP request into the sandbox and execute
    let invocation = InvocationRequest {
        func_id: id.clone(),
        method: parts.method.as_str().to_owned(),
        path: parts.uri.path().to_owned(),
        query: parts.uri.query().map(str::to_owned),
        headers: header_map(&parts.headers),
        body: body_bytes,
    };
    let result = state
        .sandbox
        .execute(&compiled.module, invocation, cold_start)
        .await;

    match result {
        Ok(resp) => {
            state.metrics.record_request("invoke", resp.status);
            tracing::info!(
                func_id = %id,
                status = resp.status,
                duration_ms = resp.execution_duration.as_secs_f64() * 1_000.0,
                cold_start,
                "invocation completed"
            );
            if !resp.stderr.is_empty() {
                tracing::warn!(func_id = %id, stderr = %String::from_utf8_lossy(&resp.stderr), "function wrote to stderr");
            }
            // empty stdout on success → 204 No Content
            let status = if resp.status == 200 && resp.body.is_empty() {
                204
            } else {
                resp.status
            };
            Response::builder()
                .status(status)
                .body(Full::new(resp.body.into()))
                .expect("valid response")
        }
        Err(e) => runtime_error_response(&state, "invoke", &e),
    }
}

/// Deploy a function from wasm bytecode in the request body.
async fn handle_upload(
    id: FunctionId,
    body: Incoming,
    state: Arc<GatewayState>,
) -> Response<Full<bytes::Bytes>> {
    let bytes = match collect_bounded(body, state.max_body_bytes).await {
        Ok(bytes) if !bytes.is_empty() => bytes,
        Ok(_) => {
            state.metrics.record_request("upload", 400);
            return error_envelope(400, "empty_body", "upload body must contain wasm bytecode");
        }
        Err(()) => {
            state.metrics.record_request("upload", 413);
            return error_envelope(
                413,
                "payload_too_large",
                "upload exceeds the configured limit",
            );
        }
    };

    match state.registry.upload(&id, &bytes) {
        Ok(()) => {
            state.metrics.record_request("upload", 200);
            json_response(
                200,
                serde_json::json!({ "function": id.as_str(), "status": "loaded" }),
            )
        }
        Err(e) => runtime_error_response(&state, "upload", &e),
    }
}

/// Unload a deployed function.
fn handle_delete(id: &FunctionId, state: &GatewayState) -> Response<Full<bytes::Bytes>> {
    match state.registry.delete(id) {
        Ok(true) => {
            state.metrics.record_request("delete", 200);
            json_response(
                200,
                serde_json::json!({ "function": id.as_str(), "status": "deleted" }),
            )
        }
        Ok(false) => {
            state.metrics.record_request("delete", 404);
            error_envelope(
                404,
                "function_not_found",
                format!("function `{id}` not found"),
            )
        }
        Err(e) => runtime_error_response(state, "delete", &e),
    }
}

/// List deployed functions.
fn handle_list(state: &GatewayState) -> Response<Full<bytes::Bytes>> {
    let functions: Vec<String> = state
        .registry
        .list()
        .iter()
        .map(|f| f.as_str().to_owned())
        .collect();
    state.metrics.record_request("list", 200);
    json_response(200, serde_json::json!({ "functions": functions }))
}

/// Prometheus text exposition of runtime + gateway metrics.
fn handle_metrics(state: &GatewayState) -> Response<Full<Bytes>> {
    state.metrics.record_request("metrics", 200);
    let encoder = prometheus::TextEncoder::new();
    let families = state.metrics.registry().gather();
    let mut buf = Vec::new();
    // Encoding cannot fail for text format.
    encoder.encode(&families, &mut buf).expect("text encoding");
    Response::builder()
        .status(200)
        .header(http::header::CONTENT_TYPE, "text/plain; version=0.0.4")
        .body(Full::new(Bytes::from(buf)))
        .expect("valid response")
}

/// Liveness probe.
fn handle_health(state: &GatewayState) -> Response<Full<Bytes>> {
    state.metrics.record_request("health", 200);
    Response::builder()
        .status(200)
        .body(Full::new(Bytes::from_static(b"ok")))
        .expect("valid response")
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Read a request body up to `limit` bytes; `Err(())` when it exceeds it.
async fn collect_bounded(body: Incoming, limit: usize) -> std::result::Result<Vec<u8>, ()> {
    let limited = Limited::new(body, limit);
    let collected = limited.collect().await.map_err(|_| ())?;
    Ok(collected.to_bytes().to_vec())
}

/// Lower-cased header name → value map (the sandbox env projection contract).
fn header_map(headers: &HeaderMap) -> HashMap<String, String> {
    headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_ascii_lowercase(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect()
}

/// Build a JSON response.
fn json_response(status: u16, body: impl Serialize) -> Response<Full<Bytes>> {
    let bytes = serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(bytes)))
        .expect("valid response")
}

/// Build a JSON error envelope response.
fn error_envelope(
    status: u16,
    code: &'static str,
    message: impl Into<String>,
) -> Response<Full<bytes::Bytes>> {
    json_response(
        status,
        ErrorEnvelope {
            error: ErrorBody {
                code,
                message: message.into(),
            },
        },
    )
}

/// Stable route label for metrics (matches the labels handlers record).
fn route_label(route: &Route) -> &'static str {
    match route {
        Route::Invoke(_) => "invoke",
        Route::Upload(_) => "upload",
        Route::Delete(_) => "delete",
        Route::List => "list",
        Route::Metrics => "metrics",
        Route::Health => "health",
    }
}

/// Map a routing error onto its envelope.
fn route_error_response(e: RouteError) -> Response<Full<bytes::Bytes>> {
    let message = match e {
        RouteError::NotFound => "no such route".to_owned(),
        RouteError::BadRequest => "malformed or unsafe function id".to_owned(),
    };
    error_envelope(e.http_status(), e.code(), message)
}

/// Map a runtime error onto its envelope, recording the request metric.
fn runtime_error_response(
    state: &GatewayState,
    route: &str,
    e: &edgewasm_runtime::Error,
) -> Response<Full<bytes::Bytes>> {
    state.metrics.record_request(route, e.http_status());
    tracing::warn!(route, code = e.code(), error = %e, "request failed");
    error_envelope(e.http_status(), e.code(), e.to_string())
}
