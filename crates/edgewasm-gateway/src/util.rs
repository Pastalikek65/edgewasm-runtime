//! Internal helpers shared by the gateway modules.

use edgewasm_runtime::Error;

/// Wrap an arbitrary failure (I/O, hyper, …) as an internal runtime error.
#[must_use]
pub(crate) fn internal(e: impl Into<anyhow::Error>) -> Error {
    Error::Internal(e.into())
}
