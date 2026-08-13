//! Canonical error taxonomy for EdgeWasm-Runtime.
//!
//! Every variant carries a stable, machine-readable [`Error::code`] used in
//! JSON error envelopes and metric labels, and a suggested
//! [`Error::http_status`] used by the gateway (see `docs/ARCHITECTURE.md`//!    §Error & status mapping for the full contract).

/// Platform-wide error type.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The requested function does not exist in the registry.
    #[error("function `{0}` not found")]
    FunctionNotFound(String),

    /// A function module could not be compiled (malformed/unsupported wasm).
    #[error("failed to compile function `{name}`: {source}")]
    CompileFailed {
        /// Function identifier.
        name: String,
        /// Underlying compilation failure.
        #[source]
        source: anyhow::Error,
    },

    /// The invocation exceeded its configured wall-clock budget.
    #[error("invocation of `{0}` exceeded the execution timeout")]
    Timeout(String),

    /// The invocation exhausted its configured memory budget.
    #[error("invocation of `{0}` exceeded the memory limit")]
    MemoryLimitExceeded(String),

    /// The invocation was interrupted by the epoch/fuel watchdog.
    #[error("invocation of `{0}` was interrupted by the execution watchdog")]
    Interrupted(String),

    /// The module ran to completion but exited with a non-zero exit code.
    #[error("function `{name}` exited with code {exit_code}")]
    NonZeroExit {
        /// Function identifier.
        name: String,
        /// Process exit code reported by the WASI runtime.
        exit_code: i32,
    },

    /// A sandbox resource (table / instance / stack) limit was hit.
    #[error("sandbox resource limit exceeded for `{0}`")]
    ResourceLimit(String),

    /// A generic internal failure that should never reach a user.
    #[error("internal error: {0}")]
    Internal(#[from] anyhow::Error),
}

/// Convenience alias used across the workspace.
pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    /// Stable, machine-readable error code (used in JSON envelopes and metrics).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::FunctionNotFound(_) => "function_not_found",
            Self::CompileFailed { .. } => "compile_failed",
            Self::Timeout(_) => "invocation_timeout",
            Self::MemoryLimitExceeded(_) => "memory_limit_exceeded",
            Self::Interrupted(_) => "invocation_interrupted",
            Self::NonZeroExit { .. } => "non_zero_exit",
            Self::ResourceLimit(_) => "resource_limit_exceeded",
            Self::Internal(_) => "internal_error",
        }
    }

    /// Suggested HTTP status code for gateway error mapping.
    #[must_use]
    pub fn http_status(&self) -> u16 {
        match self {
            Self::FunctionNotFound(_) => 404,
            Self::Timeout(_) | Self::Interrupted(_) => 504,
            Self::MemoryLimitExceeded(_) | Self::ResourceLimit(_) => 500,
            Self::CompileFailed { .. } | Self::NonZeroExit { .. } | Self::Internal(_) => 502,
        }
    }
}
