//! WASI preview 1 binding for invocations.
//!
//! Bridges an [`InvocationRequest`] into the sandbox using only standard WASI
//! facilities (see `docs/ARCHITECTURE.md` §Data binding contract):
//!
//! | HTTP concept        | WASI mapping                                  |
//! |---------------------|-----------------------------------------------|
//! | request body        | `stdin` pipe ([`MemoryInputPipe`])            |
//! | response body       | `stdout` pipe ([`MemoryOutputPipe`])          |
//! | diagnostics         | `stderr` pipe (captured, never in the body)   |
//! | method/path/query   | `EDGEWASM_*` env vars                         |
//! | headers             | `HTTP_<UPPER_SNAKE>` env vars                 |

use crate::config::RuntimeLimits;
use bytes::Bytes;
use edgewasm_core::types::InvocationRequest;
use edgewasm_core::version;
use wasmtime_wasi::WasiCtxBuilder;
use wasmtime_wasi::p1::WasiP1Ctx;
use wasmtime_wasi::p2::pipe::{MemoryInputPipe, MemoryOutputPipe};

/// A fully built WASI preview 1 context plus the pipes the host reads back.
pub struct SandboxWasi {
    /// The context stored in the wasmtime store.
    pub wasi: WasiP1Ctx,
    /// Captured stdout — becomes the HTTP response body.
    pub stdout: MemoryOutputPipe,
    /// Captured stderr — logged, never returned to the client.
    pub stderr: MemoryOutputPipe,
}

/// Project a request into `EDGEWASM_*` and `HTTP_*` environment variables.
///
/// Pure function, unit-tested independently of wasmtime.
#[must_use]
pub fn request_env(req: &InvocationRequest) -> Vec<(String, String)> {
    let mut envs = Vec::with_capacity(req.headers.len() + 6);
    envs.push(("EDGEWASM_FUNC_ID".to_owned(), req.func_id.to_string()));
    envs.push(("EDGEWASM_METHOD".to_owned(), req.method.clone()));
    envs.push(("EDGEWASM_PATH".to_owned(), req.path.clone()));
    if let Some(query) = &req.query {
        envs.push(("EDGEWASM_QUERY".to_owned(), query.clone()));
    }
    envs.push(("EDGEWASM_VERSION".to_owned(), version::VERSION.to_owned()));
    for (name, value) in &req.headers {
        envs.push((format!("HTTP_{}", sanitize_header(name)), value.clone()));
    }
    envs
}

/// Normalize a header name into an uppercase identifier: `X-Custom-Token`
/// → `X_CUSTOM_TOKEN`; non-alphanumeric characters become `_`.
#[must_use]
pub fn sanitize_header(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// Build the WASI preview 1 context for an invocation.
///
/// The request body is snapshotted into an in-memory stdin pipe; stdout and
/// stderr are captured into in-memory pipes capped at
/// `limits.max_output_bytes` each.
#[must_use]
pub fn build_wasi(req: &InvocationRequest, limits: &RuntimeLimits) -> SandboxWasi {
    let stdin = MemoryInputPipe::new(Bytes::from(req.body.clone()));
    let stdout = MemoryOutputPipe::new(limits.max_output_bytes);
    let stderr = MemoryOutputPipe::new(limits.max_output_bytes);

    let mut builder = WasiCtxBuilder::new();
    builder.stdin(stdin);
    builder.stdout(stdout.clone());
    builder.stderr(stderr.clone());

    let envs = request_env(req);
    if !envs.is_empty() {
        builder.envs(&envs);
    }
    builder.arg("edgewasm-runtime");

    SandboxWasi {
        wasi: builder.build_p1(),
        stdout,
        stderr,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use edgewasm_core::types::FunctionId;

    fn sample_request() -> InvocationRequest {
        InvocationRequest {
            func_id: FunctionId::from("json-processor"),
            method: "POST".into(),
            path: "/api/v1/functions/json-processor".into(),
            query: Some("pretty=true".into()),
            headers: [
                ("content-type".into(), "application/json".into()),
                ("x-custom-token".into(), "abc123".into()),
            ]
            .into_iter()
            .collect(),
            body: br#"{"values":[1,2,3]}"#.to_vec(),
        }
    }

    #[test]
    fn request_env_projects_request_fields() {
        let req = sample_request();
        let envs: std::collections::HashMap<_, _> = request_env(&req).into_iter().collect();
        assert_eq!(envs["EDGEWASM_FUNC_ID"], "json-processor");
        assert_eq!(envs["EDGEWASM_METHOD"], "POST");
        assert_eq!(envs["EDGEWASM_QUERY"], "pretty=true");
        assert_eq!(envs["HTTP_CONTENT_TYPE"], "application/json");
        assert_eq!(envs["HTTP_X_CUSTOM_TOKEN"], "abc123");
    }

    #[test]
    fn sanitize_header_normalizes_names() {
        assert_eq!(sanitize_header("X-Custom-Token"), "X_CUSTOM_TOKEN");
        assert_eq!(sanitize_header("content-type"), "CONTENT_TYPE");
        assert_eq!(sanitize_header("Host"), "HOST");
    }

    #[test]
    fn build_wasi_produces_p1_context() {
        let req = sample_request();
        let limits = RuntimeLimits::default();
        let wasi = build_wasi(&req, &limits);
        assert_eq!(wasi.stdout.contents().len(), 0);
        assert_eq!(wasi.stderr.contents().len(), 0);
    }
}
