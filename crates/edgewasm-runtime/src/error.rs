//! Error re-exports for the runtime crate.
//!
//! The canonical taxonomy lives in `edgewasm-core` so the gateway and the
//! runtime agree on codes and HTTP status mappings; this module is a
//! convenience re-export plus a small conversion helper.

use std::fmt;

pub use edgewasm_core::error::{Error, Result};

/// Wrap a foreign error (by its `Display` text) into [`Error::Internal`].
///
/// `wasmtime::Error` (v47) does not implement `std::error::Error`, so it
/// cannot be fed to `anyhow::Error::new`; this helper captures the message
/// instead, preserving the text used for watchdog/limit classification.
#[must_use]
pub fn internal(e: impl fmt::Display) -> Error {
    Error::Internal(anyhow::anyhow!("{e}"))
}
