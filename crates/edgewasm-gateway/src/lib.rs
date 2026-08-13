//! **edgewasm-gateway** — the async HTTP event gateway.
//!
//! Built directly on `tokio` + `hyper` (per blueprint) rather than a higher
//! level framework, so request→module routing stays explicit and auditable.
//!
//! | module      | responsibility                                            |
//! |-------------|-----------------------------------------------------------|
//! | [`server`]  | hyper accept loop, graceful shutdown, connection handling |
//! | [`router`]  | path parsing: `/api/v1/functions/{func_id}`, `/metrics`…  |
//! | [`registry`]| function discovery + hot-reload + upload/delete           |
//! | [`handlers`]| invoke / metrics / health handlers, JSON error envelopes  |
//! | [`auth`]    | API-key authentication + per-key rate limiting           |
//! | [`metrics`] | HTTP + cache Prometheus collectors                        |
//!
//! All network-facing concerns live here; sandbox concerns live in
//! `edgewasm-runtime`. The two communicate exclusively through
//! `edgewasm-core` types (`InvocationRequest` / `InvocationResponse`).

pub mod auth;
pub mod handlers;
pub mod metrics;
pub mod registry;
pub mod router;
pub mod server;
mod util;

pub use auth::{
    API_KEY_HEADER, AuthConfig, AuthError, KeyRole, ParseError, Principal, RateLimitBackend,
    RateLimitError,
};
pub use handlers::{GatewayState, dispatch};
pub use metrics::GatewayMetrics;
pub use registry::FunctionRegistry;
pub use router::{Route, RouteError, is_valid_func_id, route};
pub use server::{GatewayConfig, serve, serve_listener, serve_with_shutdown};

/// Crate version (mirrors `edgewasm-core::version`).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
