//! The function module model.
//!
//! A [`WasmModule`] is raw, uncompiled wasm bytecode plus the identity and
//! fingerprinting that drive the compilation pipeline and hot-reload:
//!
//! * the **SHA-256 fingerprint** is the cache key — a changed bytecode is a
//!   new key, so the LRU never serves stale compiled code;
//! * the **mtime** is a cheap change detector for file-backed modules.

use crate::error::{Error, Result};
use edgewasm_core::types::FunctionId;
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

/// Content fingerprint of a module, used as the cache key and for hot-reload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint {
    /// SHA-256 of the wasm bytecode.
    pub sha256: [u8; 32],
    /// Source mtime at fingerprint time (may be `None` for in-memory uploads).
    pub mtime: Option<SystemTime>,
}

impl Fingerprint {
    /// Fingerprint bytecode plus an optional source mtime.
    #[must_use]
    pub fn of(bytes: &[u8], mtime: Option<SystemTime>) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        Self {
            sha256: hasher.finalize().into(),
            mtime,
        }
    }

    /// Hex string of the content hash (used in artifact filenames).
    #[must_use]
    pub fn hex(&self) -> String {
        let mut s = String::with_capacity(64);
        for byte in self.sha256 {
            use std::fmt::Write as _;
            let _ = write!(s, "{byte:02x}");
        }
        s
    }
}

/// A loaded, uncompiled function module.
#[derive(Clone)]
pub struct WasmModule {
    /// Stable function id (matches `<id>.wasm` in the modules directory).
    pub id: FunctionId,
    /// Wasm bytecode.
    pub bytes: Arc<[u8]>,
    /// Fingerprint at load time.
    pub fingerprint: Fingerprint,
    /// Source path, when file-backed (uploads have no path).
    path: Option<Arc<Path>>,
}

impl WasmModule {
    /// Build a module from in-memory bytes (e.g. an upload).
    #[must_use]
    pub fn from_bytes(id: FunctionId, bytes: Vec<u8>) -> Self {
        Self {
            fingerprint: Fingerprint::of(&bytes, None),
            id,
            bytes: Arc::from(bytes),
            path: None,
        }
    }

    /// Load a module from a `*.wasm` file; the function id is the file stem.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Internal`] if the file cannot be read.
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let bytes = std::fs::read(path)
            .map_err(|e| Error::Internal(anyhow::anyhow!("read {}: {e}", path.display())))?;
        let mtime = std::fs::metadata(path).ok().and_then(|m| m.modified().ok());
        let fingerprint = Fingerprint::of(&bytes, mtime);
        let id = FunctionId::from(path.file_stem().and_then(OsStr::to_str).unwrap_or("module"));
        Ok(Self {
            id,
            bytes: Arc::from(bytes),
            fingerprint,
            path: Some(Arc::from(path)),
        })
    }

    /// Re-read a file-backed module and return `Some(new)` when it changed.
    ///
    /// This is the hot-reload hook: callers compare fingerprints and swap the
    /// compiled entry when they differ. It reads and hashes the full file, so
    /// call it on a **configurable interval** (the registry, STEP 4) — never
    /// on the per-invocation hot path.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Internal`] if the source file disappeared or cannot
    /// be read (the previous module stays active).
    pub fn refresh(&self) -> Result<Option<Self>> {
        let Some(path) = self.path.as_deref() else {
            return Ok(None);
        };
        let bytes = std::fs::read(path)
            .map_err(|e| Error::Internal(anyhow::anyhow!("refresh {}: {e}", path.display())))?;
        let mtime = std::fs::metadata(path).ok().and_then(|m| m.modified().ok());
        let fingerprint = Fingerprint::of(&bytes, mtime);
        if fingerprint.sha256 == self.fingerprint.sha256 {
            return Ok(None);
        }
        Ok(Some(Self {
            id: self.id.clone(),
            bytes: Arc::from(bytes),
            fingerprint,
            path: self.path.clone(),
        }))
    }

    /// Source path, when file-backed.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}

/// Convenience accessor used by the loader/registry.
#[must_use]
pub fn module_path(id: &FunctionId, dir: &Path) -> PathBuf {
    dir.join(format!("{id}.wasm"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_changes_with_content() {
        let a = Fingerprint::of(b"hello", None);
        let b = Fingerprint::of(b"hello!", None);
        assert_ne!(a, b);
        assert_eq!(a, Fingerprint::of(b"hello", None));
    }

    #[test]
    fn fingerprint_hex_is_64_chars() {
        let fp = Fingerprint::of(b"hello", None);
        assert_eq!(fp.hex().len(), 64);
    }

    #[test]
    fn from_path_derives_id_and_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("json-processor.wasm");
        std::fs::write(&path, b"\0asm\x01\x00\x00\x00").unwrap();
        let module = WasmModule::from_path(&path).unwrap();
        assert_eq!(module.id.as_str(), "json-processor");
        assert_eq!(&*module.bytes, b"\0asm\x01\x00\x00\x00");
        assert!(module.path().is_some());
    }

    #[test]
    fn refresh_detects_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.wasm");
        std::fs::write(&path, b"version-1").unwrap();
        let module = WasmModule::from_path(&path).unwrap();

        // unchanged -> None
        assert!(module.refresh().unwrap().is_none());

        // changed content -> Some(new) with a different fingerprint
        std::fs::write(&path, b"version-2").unwrap();
        let changed = module.refresh().unwrap().expect("changed");
        assert_ne!(changed.fingerprint.sha256, module.fingerprint.sha256);
    }
}
