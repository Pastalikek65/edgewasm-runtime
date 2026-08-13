//! `edgewasmd compile` — AOT-precompile a wasm module to a native artifact.
//!
//! Produces the same `{id}.{fingerprint}.ewrpc`-style artifact the gateway's
//! on-disk cache would, so operators can pre-warm a deployment and skip
//! compilation entirely at startup.

use crate::cli::CompileArgs;
use edgewasm_core::types::FunctionId;
use edgewasm_runtime::config::RuntimeLimits;
use edgewasm_runtime::{RuntimeEngine, WasmModule};

/// Compile `--module` and write the serialized artifact to `--out`.
///
/// # Errors
///
/// Returns on unreadable input, compile failure, or an unwritable output.
pub(crate) fn run(args: CompileArgs) -> anyhow::Result<()> {
    let bytes = std::fs::read(&args.module)?;
    let stem = args
        .module
        .file_stem()
        .map_or_else(|| "module".to_owned(), |s| s.to_string_lossy().into_owned());
    let module = WasmModule::from_bytes(FunctionId::from(stem), bytes);

    let engine = RuntimeEngine::new(RuntimeLimits::default())?;
    let compiled = edgewasm_runtime::aot::compile(&engine, &module)?;
    let artifact = compiled.serialize()?;

    let out = args.out.unwrap_or_else(|| {
        let mut path = args.module.clone();
        path.set_extension("ewrpc");
        path
    });
    std::fs::write(&out, &artifact)?;
    tracing::info!(
        module = %args.module.display(),
        out = %out.display(),
        bytes = artifact.len(),
        "AOT artifact written"
    );
    Ok(())
}
