//! In-memory compiled-module caching and the resolution pipeline.
//!
//! * [`LruModuleCache`] — thread-safe, byte-budgeted LRU of compiled modules
//!   (`Arc<CompiledModule>`), keyed by `(func_id, content SHA-256)`. Hits are
//!   zero-compilation instantiation: the <2 ms hot-path cold-start target.
//! * [`FunctionLoader`] — the three-tier resolution pipeline
//!   **LRU → AOT disk artifact → compile** with per-function single-flight
//!   (concurrent cold misses compile exactly once), the outcome (hot/cold)
//!   reported so the gateway can drive the cold-start metric.

use crate::aot::{AotCache, CompiledModule, compile};
use crate::engine::RuntimeEngine;
use crate::error::Result;
use crate::module::WasmModule;
use edgewasm_core::types::FunctionId;
use lru::LruCache;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Cache key: function id + content fingerprint (a changed bytecode is a new
/// key, so stale compiled code is never served after hot-reload).
pub type CacheKey = (FunctionId, [u8; 32]);

/// State guarded by the cache mutex.
struct Inner {
    cache: LruCache<CacheKey, Arc<CompiledModule>>,
    bytes: usize,
}

/// A thread-safe, byte-budgeted LRU cache of compiled modules.
#[derive(Clone)]
pub struct LruModuleCache {
    inner: Arc<Mutex<Inner>>,
    max_bytes: usize,
    hits: Arc<AtomicU64>,
    misses: Arc<AtomicU64>,
}

impl LruModuleCache {
    /// Create a cache bounded by `max_bytes` of source bytecode and at most
    /// `max_entries` entries.
    ///
    /// # Panics
    ///
    /// Never: the entry capacity is clamped to at least one.
    #[must_use]
    pub fn new(max_bytes: usize, max_entries: usize) -> Self {
        let capacity = NonZeroUsize::new(max_entries.max(1)).expect("max_entries >= 1");
        Self {
            inner: Arc::new(Mutex::new(Inner {
                cache: LruCache::new(capacity),
                bytes: 0,
            })),
            max_bytes: max_bytes.max(1),
            hits: Arc::new(AtomicU64::new(0)),
            misses: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Look up a compiled module, promoting it to most-recently-used.
    #[must_use]
    pub fn get(&self, key: &CacheKey) -> Option<Arc<CompiledModule>> {
        let mut inner = self.inner.lock();
        if let Some(module) = inner.cache.get(key) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            Some(Arc::clone(module))
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            None
        }
    }

    /// Insert a compiled module, evicting least-recently-used entries until
    /// the byte budget is satisfied.
    pub fn insert(&self, key: CacheKey, module: Arc<CompiledModule>) {
        let size = module.size_bytes();
        let mut inner = self.inner.lock();
        if let Some(evicted) = inner.cache.put(key, module) {
            inner.bytes = inner.bytes.saturating_sub(evicted.size_bytes());
        }
        inner.bytes += size;
        while inner.bytes > self.max_bytes {
            let Some((_, evicted)) = inner.cache.pop_lru() else {
                break;
            };
            inner.bytes = inner.bytes.saturating_sub(evicted.size_bytes());
        }
    }

    /// Number of cached entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.lock().cache.len()
    }

    /// Whether the cache is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Total cached source bytecode.
    #[must_use]
    pub fn size_bytes(&self) -> usize {
        self.inner.lock().bytes
    }

    /// Lifetime cache hits.
    #[must_use]
    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    /// Lifetime cache misses.
    #[must_use]
    pub fn misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }

    /// Drop every entry for a function (all fingerprints — used on delete).
    pub fn remove_function(&self, id: &FunctionId) {
        let mut inner = self.inner.lock();
        let doomed: Vec<CacheKey> = inner
            .cache
            .iter()
            .filter(|(key, _)| &key.0 == id)
            .map(|(key, _)| key.clone())
            .collect();
        for key in doomed {
            if let Some(evicted) = inner.cache.pop(&key) {
                inner.bytes = inner.bytes.saturating_sub(evicted.size_bytes());
            }
        }
    }

    /// Drop every entry.
    pub fn clear(&self) {
        let mut inner = self.inner.lock();
        inner.cache.clear();
        inner.bytes = 0;
    }
}

/// How a module was resolved by the loader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadOutcome {
    /// Served from the in-memory LRU (zero compilation/deserialization).
    Hot,
    /// Compiled or deserialized from disk — the cold-start path.
    Cold,
}

/// Three-tier module resolution: **LRU → AOT disk → compile**, with
/// per-function single-flight so a burst of concurrent cold misses triggers
/// exactly one compile/deserialize.
#[derive(Clone)]
pub struct FunctionLoader {
    engine: Arc<RuntimeEngine>,
    lru: LruModuleCache,
    aot: Option<AotCache>,
    /// Per-function in-flight locks, bounded by the function count and shared
    /// across clones so single-flight holds for every loader view.
    compile_locks: Arc<Mutex<HashMap<FunctionId, Arc<Mutex<()>>>>>,
}

impl FunctionLoader {
    /// Build a loader. Pass `aot: None` to disable the on-disk artifact tier.
    #[must_use]
    pub fn new(engine: Arc<RuntimeEngine>, lru: LruModuleCache, aot: Option<AotCache>) -> Self {
        Self {
            engine,
            lru,
            aot,
            compile_locks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// The in-memory LRU (for metrics and inspection).
    #[must_use]
    pub fn lru(&self) -> &LruModuleCache {
        &self.lru
    }

    /// Drop all cached state for a function: in-memory LRU entries (every
    /// fingerprint) and on-disk AOT artifacts. Used by `DELETE`.
    pub fn evict(&self, id: &FunctionId) {
        self.lru.remove_function(id);
        if let Some(aot) = &self.aot {
            match aot.remove_for(id) {
                Ok(0) => {}
                Ok(n) => tracing::debug!(func_id = %id, artifacts = n, "removed AOT artifacts"),
                Err(e) => {
                    tracing::warn!(func_id = %id, error = %e, "failed to remove AOT artifacts");
                }
            }
        }
    }

    /// Resolve a module into a compiled form, returning the outcome.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::CompileFailed`] when the bytecode cannot be
    /// compiled, or [`crate::Error::Internal`] on artifact I/O failures.
    pub fn load(&self, module: &WasmModule) -> Result<(Arc<CompiledModule>, LoadOutcome)> {
        let key = (module.id.clone(), module.fingerprint.sha256);

        // 1. hot path: in-memory LRU
        if let Some(compiled) = self.lru.get(&key) {
            return Ok((compiled, LoadOutcome::Hot));
        }

        // 2. single-flight: serialize the cold path per function so N
        //    concurrent misses compile/deserialize exactly once.
        let lock = self.compile_lock(&module.id);
        let _guard = lock.lock();

        // 3. re-check the LRU: the caller that held the lock before us has
        //    already populated the cache — serve their result (no double
        //    compile, and they report as `Hot` which is accurate for them).
        if let Some(compiled) = self.lru.get(&key) {
            return Ok((compiled, LoadOutcome::Hot));
        }

        // 4. warm path: persisted AOT artifact
        if let Some(aot) = &self.aot {
            if let Some(compiled) = aot.load(&self.engine, module)? {
                self.lru.insert(key, Arc::clone(&compiled));
                return Ok((compiled, LoadOutcome::Cold));
            }
        }

        // 5. cold path: compile, persist, cache
        let compiled = compile(&self.engine, module)?;
        if let Some(aot) = &self.aot {
            aot.store(&compiled)?;
        }
        self.lru.insert(key, Arc::clone(&compiled));
        Ok((compiled, LoadOutcome::Cold))
    }

    /// Get (or create) the per-function in-flight lock.
    fn compile_lock(&self, id: &FunctionId) -> Arc<Mutex<()>> {
        let mut locks = self.compile_locks.lock();
        locks
            .entry(id.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }
}
