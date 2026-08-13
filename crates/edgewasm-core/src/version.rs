//! Single source of truth for version strings.

/// Runtime version, injected at build time from the workspace manifest.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
