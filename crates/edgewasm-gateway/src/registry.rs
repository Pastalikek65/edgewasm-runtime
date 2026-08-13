//! The function registry: discovery, hot-reload, and upload/delete.
//!
//! Owns the authoritative set of [`WasmModule`]s (fingerprinted bytecode) and
//! routes every resolution through the compile-cache pipeline
//! ([`FunctionLoader`]): LRU → AOT disk artifact → compile.

use crate::router::is_valid_func_id;
use crate::util::internal;
use edgewasm_core::types::FunctionId;
use edgewasm_runtime::module::module_path;
use edgewasm_runtime::{CompiledModule, Error, FunctionLoader, LoadOutcome, Result, WasmModule};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The set of deployed functions and the loader that compiles/caches them.
pub struct FunctionRegistry {
    modules_dir: PathBuf,
    loader: FunctionLoader,
    modules: Mutex<HashMap<FunctionId, WasmModule>>,
}

impl FunctionRegistry {
    /// Build an empty registry over `modules_dir`.
    #[must_use]
    pub fn new(modules_dir: impl Into<PathBuf>, loader: FunctionLoader) -> Self {
        Self {
            modules_dir: modules_dir.into(),
            loader,
            modules: Mutex::new(HashMap::new()),
        }
    }

    /// The directory scanned for `*.wasm` functions.
    #[must_use]
    pub fn modules_dir(&self) -> &Path {
        &self.modules_dir
    }

    /// Discover and load every `*.wasm` file in the modules directory.
    ///
    /// Unreadable files are skipped with a warning (one bad file must not
    /// take down the gateway); a missing directory is created.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Internal`] when the directory cannot be read.
    #[allow(clippy::too_many_lines)]
    pub fn scan(&self) -> Result<usize> {
        std::fs::create_dir_all(&self.modules_dir).map_err(internal)?;
        let mut found = 0;
        for entry in std::fs::read_dir(&self.modules_dir).map_err(internal)? {
            let entry = entry.map_err(internal)?;
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "wasm") {
                match WasmModule::from_path(&path) {
                    Ok(module) => {
                        tracing::info!(
                            func_id = %module.id,
                            bytes = module.bytes.len(),
                            "discovered function"
                        );
                        self.modules.lock().insert(module.id.clone(), module);
                        found += 1;
                    }
                    Err(e) => tracing::warn!(
                        path = %path.display(),
                        error = %e,
                        "skipping unreadable module"
                    ),
                }
            }
        }
        Ok(found)
    }

    /// Resolve a function id to a compiled module through the cache pipeline.
    ///
    /// # Errors
    ///
    /// Returns [`Error::FunctionNotFound`] for unknown ids, or a
    /// compile/artifact error from the loader.
    pub fn resolve(&self, id: &FunctionId) -> Result<(Arc<CompiledModule>, LoadOutcome)> {
        let module = self
            .get(id)
            .ok_or_else(|| Error::FunctionNotFound(id.to_string()))?;
        self.loader.load(&module)
    }

    /// The current fingerprint snapshot of a function, if deployed.
    #[must_use]
    pub fn get(&self, id: &FunctionId) -> Option<WasmModule> {
        self.modules.lock().get(id).cloned()
    }

    /// Deployed function ids, sorted for stable output.
    #[must_use]
    pub fn list(&self) -> Vec<FunctionId> {
        let mut ids: Vec<FunctionId> = self.modules.lock().keys().cloned().collect();
        ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        ids
    }

    /// Deploy (or replace) a function from raw wasm bytecode.
    ///
    /// The id is validated (charset/path-traversal) and the bytecode is
    /// written to `<modules_dir>/<id>.wasm`, making it file-backed (and
    /// therefore hot-reloadable) immediately.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Internal`] for invalid ids or I/O failures.
    pub fn upload(&self, id: &FunctionId, bytes: &[u8]) -> Result<()> {
        if !is_valid_func_id(id.as_str()) {
            return Err(Error::Internal(anyhow::anyhow!(
                "invalid function id `{id}`"
            )));
        }
        std::fs::create_dir_all(&self.modules_dir).map_err(internal)?;
        let path = module_path(id, &self.modules_dir);
        std::fs::write(&path, bytes).map_err(internal)?;
        let module = WasmModule::from_path(&path)?;
        tracing::info!(func_id = %id, bytes = bytes.len(), "function deployed");
        self.modules.lock().insert(id.clone(), module);
        Ok(())
    }

    /// Unload a function: remove the source file, the registry entry, the
    /// in-memory compiled entry and the on-disk AOT artifacts.
    ///
    /// Returns `Ok(true)` when the function existed, `Ok(false)` otherwise.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Internal`] on unexpected I/O failures.
    pub fn delete(&self, id: &FunctionId) -> Result<bool> {
        let existed = self.modules.lock().remove(id).is_some();
        if !existed {
            return Ok(false);
        }
        let path = module_path(id, &self.modules_dir);
        if let Err(e) = std::fs::remove_file(&path) {
            tracing::warn!(path = %path.display(), error = %e, "failed to remove source file");
        }
        self.loader.evict(id);
        tracing::info!(func_id = %id, "function unloaded");
        Ok(true)
    }

    /// Hot-reload check: re-read every file-backed module and swap entries
    /// whose bytecode changed. Returns the number of reloaded functions.
    ///
    /// Call on a **configurable interval** (the gateway spawns a refresh
    /// task) — never on the per-invocation hot path.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Internal`] only for unexpected failures; a source
    /// file that disappeared keeps serving its previous module (logged).
    pub fn refresh(&self) -> Result<usize> {
        let snapshots: Vec<WasmModule> = {
            let modules = self.modules.lock();
            modules.values().cloned().collect()
        };
        let mut changed = 0;
        for module in snapshots {
            match module.refresh() {
                Ok(Some(new)) => {
                    tracing::info!(func_id = %new.id, "function hot-reloaded");
                    self.modules.lock().insert(new.id.clone(), new);
                    changed += 1;
                }
                Ok(None) => {}
                Err(e) => tracing::warn!(
                    func_id = %module.id,
                    error = %e,
                    "refresh failed; keeping previous module"
                ),
            }
        }
        Ok(changed)
    }
}
