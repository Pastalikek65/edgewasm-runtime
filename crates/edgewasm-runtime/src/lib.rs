//! **edgewasm-runtime** — the WASM/WASI execution engine.
//!
//! Owns everything between "compiled module" and "function output":
//!
//! | module      | responsibility                                              |
//! |-------------|-------------------------------------------------------------|
//! | [`config`]  | [`RuntimeLimits`]: memory/time/output caps, budget selection |
//! | [`engine`]  | wasmtime [`Engine`] lifecycle + epoch watchdog ticker       |
//! | [`limiter`] | [`SandboxLimiter`]: hard resource caps + failure tracking   |
//! | [`wasi`]    | WASI p1 context: request → env vars, stdin/stdout pipes     |
//! | [`sandbox`] | per-invocation store, budget, timeout envelope, capture     |
//! | [`metrics`] | Prometheus instrumentation                                  |
//!
//! The crate is intentionally sandbox-only: it knows nothing about HTTP.
//! `edgewasm-gateway` supplies the network side.
//!
//! ## Safety note
//!
//! AOT artifact deserialization (`Module::deserialize`, STEP 3) is the single
//! `unsafe` escape hatch in the workspace; it will be scoped to the `aot`
//! module with an explicit allow + safety justification (artifact integrity
//! is guaranteed by SHA-256 fingerprints produced by our own compiler).

pub mod aot;
pub mod cache;
pub mod config;
pub mod engine;
pub mod error;
pub mod limiter;
pub mod metrics;
pub mod module;
pub mod sandbox;
pub mod wasi;

pub use aot::{AotCache, CompiledModule};
pub use cache::{FunctionLoader, LoadOutcome, LruModuleCache};
pub use config::{ExecutionBudget, RuntimeLimits};
pub use edgewasm_core; // re-export the shared vocabulary for convenience
pub use edgewasm_core::error::{Error, Result};
pub use engine::RuntimeEngine;
pub use limiter::{LimitKind, SandboxLimiter};
pub use metrics::{ActiveSandboxGuard, RuntimeMetrics};
pub use module::{Fingerprint, WasmModule};
pub use sandbox::Sandbox;

/// Crate version (mirrors `edgewasm-core::version`).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
