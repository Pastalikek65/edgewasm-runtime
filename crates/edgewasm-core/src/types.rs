//! Domain types shared across the platform (gateway ↔ runtime boundary).

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;

/// Stable identifier of a deployed function (e.g. `json-processor`).
///
/// Maps 1:1 to `<func_id>.wasm` in the modules directory and to the
/// `/api/v1/functions/{func_id}` route.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FunctionId(pub String);

impl FunctionId {
    /// Borrow the underlying string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for FunctionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for FunctionId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl From<String> for FunctionId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

/// Everything the gateway knows about an incoming HTTP request, normalized
/// into the shape the WASM sandbox consumes.
///
/// Data binding strategy (see `docs/ARCHITECTURE.md` §Data binding contract):
/// method/path/headers are projected into WASI environment variables, the
/// request body is streamed into the module via WASI `stdin`, and the module's
/// `stdout` becomes the HTTP response body.
#[derive(Debug, Clone)]
pub struct InvocationRequest {
    /// Target function identifier.
    pub func_id: FunctionId,
    /// HTTP method (upper-case, e.g. `GET`).
    pub method: String,
    /// Request path (e.g. `/api/v1/functions/json-processor`).
    pub path: String,
    /// Raw query string without leading `?` (if any).
    pub query: Option<String>,
    /// Lower-cased header name → value map.
    pub headers: HashMap<String, String>,
    /// Request body bytes (may be empty).
    pub body: Vec<u8>,
}

impl InvocationRequest {
    /// Convenience accessor for a single header.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

/// Result of executing a function inside the sandbox.
#[derive(Debug, Clone)]
pub struct InvocationResponse {
    /// Function that produced this response.
    pub func_id: FunctionId,
    /// HTTP status derived from exit code + runtime outcome.
    pub status: u16,
    /// Body produced by the function (its captured stdout).
    pub body: Vec<u8>,
    /// Captured stderr — surfaced in logs, never in the HTTP body.
    pub stderr: Vec<u8>,
    /// Wall-clock duration of the sandboxed execution.
    pub execution_duration: std::time::Duration,
    /// Whether the module was already compiled (cache hit) or compiled on demand.
    pub cold_start: bool,
}
