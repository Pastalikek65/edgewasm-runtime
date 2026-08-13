//! Ahead-of-time compilation and the on-disk artifact cache.
//!
//! Compiling wasm bytecode to native machine code is the expensive part of a
//! cold start. This module:
//!
//! 1. [`compile`] — turns bytecode into a native-code [`CompiledModule`]
//!    (the cold path; on the hot path this is never called);
//! 2. [`AotCache`] — persists serialized native-code artifacts to disk so a
//!    process restart skips compilation entirely.
//!
//! ## Safety
//!
//! [`wasmtime::Module::deserialize`] is `unsafe`: it loads raw native code
//! without re-validating wasm bytecode. This is the **single audited
//! `unsafe` site in the workspace** (the workspace hard-forbids `unsafe`;
//! this crate relaxes it to `deny` — see its `Cargo.toml`), justified as
//! follows:
//!
//! * artifacts are only ever produced by our own [`CompiledModule::serialize`]
//!   (wasmtime's own serializer) for this exact engine configuration;
//! * artifact names embed the SHA-256 of the source bytecode they were
//!   compiled from, and [`AotCache::load`] only deserializes a file whose
//!   name matches the requested fingerprint — a stale or version-mismatched
//!   artifact can therefore never be loaded, and corrupted data fails
//!   deserialization and is removed and recompiled;
//! * the artifact directory is **server-owned state** (`--aot-dir`): the
//!   name check authenticates provenance/freshness, not content against a
//!   local attacker — anyone able to write that directory can equally
//!   replace the runtime binary, so it sits outside the sandbox threat model.

use crate::engine::RuntimeEngine;
use crate::error::{Error, Result, internal};
use crate::module::{Fingerprint, WasmModule};
use edgewasm_core::types::FunctionId;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use wasmtime::Module;

/// Uniqueness counter for temp artifact names, so concurrent writers (even
/// across processes, via the pid prefix) never collide on the same file.
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// File extension for compiled artifacts.
pub const ARTIFACT_EXT: &str = "ewrpc";

/// A wasm module compiled to native code, ready for instantiation.
pub struct CompiledModule {
    /// Function identifier.
    pub id: FunctionId,
    /// The compiled wasmtime module.
    pub module: Module,
    /// Fingerprint of the source bytecode.
    pub fingerprint: Fingerprint,
    /// Size of the source bytecode (LRU-budget proxy).
    pub wasm_bytes: usize,
}

impl CompiledModule {
    /// Source bytecode size — the LRU byte-budget proxy.
    ///
    /// Native machine code typically occupies several times the bytecode
    /// size; size the cache byte budget with that in mind.
    #[must_use]
    pub fn size_bytes(&self) -> usize {
        self.wasm_bytes
    }

    /// Serialize to a portable native-code artifact.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Internal`] when serialization is unsupported for this
    /// engine configuration.
    pub fn serialize(&self) -> Result<Vec<u8>> {
        self.module.serialize().map_err(internal)
    }
}

/// Compile bytecode into a native-code module (AOT cold path).
///
/// # Errors
///
/// Returns [`Error::CompileFailed`] when the bytecode is malformed.
pub fn compile(engine: &RuntimeEngine, module: &WasmModule) -> Result<Arc<CompiledModule>> {
    let wasmtime_module = engine.compile(&module.bytes)?;
    Ok(Arc::new(CompiledModule {
        id: module.id.clone(),
        module: wasmtime_module,
        fingerprint: module.fingerprint,
        wasm_bytes: module.bytes.len(),
    }))
}

/// On-disk artifact cache.
///
/// Layout: `<dir>/<func_id>.<sha256-hex>.ewrpc`
#[derive(Clone)]
pub struct AotCache {
    dir: PathBuf,
}

impl AotCache {
    /// Create (if needed) the artifact directory.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Internal`] when the directory cannot be created.
    pub fn new(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)
            .map_err(|e| Error::Internal(anyhow::anyhow!("create {}: {e}", dir.display())))?;
        Ok(Self { dir })
    }

    /// The artifact directory.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Path of the artifact for a given module identity.
    #[must_use]
    pub fn artifact_path(&self, id: &FunctionId, fingerprint: &Fingerprint) -> PathBuf {
        self.dir
            .join(format!("{id}.{}.{ARTIFACT_EXT}", fingerprint.hex()))
    }

    /// Try to load a compiled module from disk.
    ///
    /// Returns `Ok(None)` when no artifact exists, and also when an existing
    /// artifact fails to deserialize (it is removed so the next attempt
    /// recompiles — e.g. after a wasmtime upgrade invalidates old artifacts).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Internal`] on I/O failures while reading.
    pub fn load(
        &self,
        engine: &RuntimeEngine,
        module: &WasmModule,
    ) -> Result<Option<Arc<CompiledModule>>> {
        let path = self.artifact_path(&module.id, &module.fingerprint);
        if !path.exists() {
            return Ok(None);
        }
        let bytes = std::fs::read(&path).map_err(internal)?;
        // SAFETY: see module-level safety note — artifacts are written by our
        // own serializer, gated by the fingerprint embedded in the filename,
        // and the aot dir is server-owned state outside the sandbox model.
        #[allow(unsafe_code)]
        let deserialized = unsafe { Module::deserialize(engine.engine(), &bytes) };
        match deserialized {
            Ok(native) => Ok(Some(Arc::new(CompiledModule {
                id: module.id.clone(),
                module: native,
                fingerprint: module.fingerprint,
                wasm_bytes: module.bytes.len(),
            }))),
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "stale AOT artifact; removing and recompiling"
                );
                let _ = std::fs::remove_file(&path);
                Ok(None)
            }
        }
    }

    /// Persist a compiled module as an artifact (crash-safe atomic write).
    ///
    /// The artifact is written to a uniquely named temp file, **fsynced**, and
    /// atomically renamed into place, so a crash at any point leaves either
    /// the previous artifact or the new one — never a torn file. Temp files
    /// are cleaned up on failure.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Internal`] when serialization or the write fails.
    pub fn store(&self, module: &CompiledModule) -> Result<()> {
        let path = self.artifact_path(&module.id, &module.fingerprint);
        if path.exists() {
            return Ok(()); // already cached
        }
        let bytes = module.serialize()?;
        let tmp = path.with_extension(format!(
            "tmp-{}-{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed),
        ));

        let mut file = std::fs::File::create(&tmp).map_err(internal)?;
        if let Err(e) = file.write_all(&bytes) {
            let _ = std::fs::remove_file(&tmp);
            return Err(internal(e));
        }
        if let Err(e) = file.sync_all() {
            let _ = std::fs::remove_file(&tmp);
            return Err(internal(e));
        }
        drop(file);

        if let Err(e) = std::fs::rename(&tmp, &path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(internal(e));
        }
        // Best-effort directory fsync so the rename itself survives a crash.
        #[cfg(unix)]
        if let Ok(dir) = std::fs::File::open(&self.dir) {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    /// Remove every on-disk artifact for a function (all fingerprint
    /// versions, e.g. on `DELETE`). Temp files are left alone.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Internal`] when the artifact directory cannot be read
    /// or an artifact cannot be removed.
    pub fn remove_for(&self, id: &FunctionId) -> Result<usize> {
        let prefix = format!("{id}.");
        let suffix = format!(".{ARTIFACT_EXT}");
        let mut removed = 0;
        for entry in std::fs::read_dir(&self.dir).map_err(internal)? {
            let entry = entry.map_err(internal)?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.starts_with(&prefix) && name.ends_with(&suffix) {
                std::fs::remove_file(entry.path()).map_err(internal)?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}
