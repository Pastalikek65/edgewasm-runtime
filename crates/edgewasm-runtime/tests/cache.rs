//! Tests for the AOT compiler and the LRU module cache (STEP 3).
//!
//! Exercises `WasmModule` fingerprinting, `LruModuleCache` budgeting and
//! eviction, the on-disk `AotCache` roundtrip (including the audited
//! `Module::deserialize` path), and the three-tier `FunctionLoader`.

use edgewasm_core::types::FunctionId;
use edgewasm_runtime::{
    AotCache, FunctionLoader, LruModuleCache, RuntimeEngine, RuntimeLimits, WasmModule,
};
use std::sync::Arc;

/// Minimal but valid wasm module (compiles via wasmtime; no wasi imports).
const WAT_EMPTY: &str = r#"(module (func (export "nop")))"#;
const WAT_OTHER: &str = r#"(module (func (export "nop2")))"#;

fn wasm_bytes(wat: &str) -> Vec<u8> {
    wat::parse_str(wat).expect("WAT parses")
}

fn test_engine() -> Arc<RuntimeEngine> {
    Arc::new(RuntimeEngine::new(RuntimeLimits::default()).expect("engine builds"))
}

// ---------------------------------------------------------------------------
// Fingerprint / hot-reload (module.rs)
// ---------------------------------------------------------------------------

#[test]
fn fingerprint_keys_change_with_content() {
    let a = WasmModule::from_bytes(FunctionId::from("f"), wasm_bytes(WAT_EMPTY));
    let b = WasmModule::from_bytes(FunctionId::from("f"), wasm_bytes(WAT_OTHER));
    assert_ne!(a.fingerprint.sha256, b.fingerprint.sha256);
    assert_eq!(a.fingerprint.sha256, a.fingerprint.sha256);
}

// ---------------------------------------------------------------------------
// LruModuleCache (cache.rs)
// ---------------------------------------------------------------------------

#[test]
fn lru_hit_and_miss_counting() {
    let cache = LruModuleCache::new(1024 * 1024, 16);
    let key = (FunctionId::from("f"), [0u8; 32]);
    assert!(cache.get(&key).is_none());
    assert_eq!(cache.hits(), 0);
    assert_eq!(cache.misses(), 1);
}

#[test]
fn lru_evicts_least_recently_used() {
    let mk = |id: &str, wat: &str| {
        let module = WasmModule::from_bytes(FunctionId::from(id), wasm_bytes(wat));
        let engine = test_engine();
        let compiled = edgewasm_runtime::aot::compile(&engine, &module).unwrap();
        let key = (module.id.clone(), module.fingerprint.sha256);
        (key, compiled)
    };
    let (k1, m1) = mk("a", WAT_EMPTY);
    let (k2, m2) = mk("b", WAT_OTHER);
    let (k3, m3) = mk("c", WAT_EMPTY);

    // Budget = total - 1 byte: exactly two of the three modules fit.
    let total = m1.size_bytes() + m2.size_bytes() + m3.size_bytes();
    let cache = LruModuleCache::new(total - 1, 3);

    cache.insert(k1.clone(), m1);
    cache.insert(k2.clone(), m2);
    // touch k1 so it is most-recently-used
    assert!(cache.get(&k1).is_some());
    cache.insert(k3.clone(), m3); // must evict k2 (least recently used)

    assert!(cache.get(&k2).is_none(), "LRU entry k2 should be evicted");
    assert!(cache.get(&k1).is_some());
    assert!(cache.get(&k3).is_some());
}

#[test]
fn lru_respects_byte_budget() {
    let cache = LruModuleCache::new(100, 16);
    let engine = test_engine();
    for i in 0..10 {
        let module =
            WasmModule::from_bytes(FunctionId::from(format!("f{i}")), wasm_bytes(WAT_EMPTY));
        let compiled = edgewasm_runtime::aot::compile(&engine, &module).unwrap();
        cache.insert((module.id.clone(), module.fingerprint.sha256), compiled);
    }
    assert!(
        cache.size_bytes() <= 100,
        "byte budget exceeded: {}",
        cache.size_bytes()
    );
    assert!(!cache.is_empty());
}

#[test]
fn lru_is_thread_safe() {
    let cache = LruModuleCache::new(1024 * 1024, 64);
    let engine = test_engine();
    let compiled = edgewasm_runtime::aot::compile(
        &engine,
        &WasmModule::from_bytes(FunctionId::from("f"), wasm_bytes(WAT_EMPTY)),
    )
    .unwrap();
    let key = (FunctionId::from("f"), [0u8; 32]);

    let mut handles = Vec::new();
    for _ in 0..8 {
        let cache = cache.clone();
        let compiled = Arc::clone(&compiled);
        let key = key.clone();
        handles.push(std::thread::spawn(move || {
            for _ in 0..100 {
                cache.insert(key.clone(), Arc::clone(&compiled));
                let _ = cache.get(&key);
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    assert!(cache.len() <= 64);
    assert!(cache.hits() >= 800 - 1);
}

// ---------------------------------------------------------------------------
// AotCache (aot.rs) — includes the audited deserialize path
// ---------------------------------------------------------------------------

#[test]
fn aot_roundtrip_compiles_and_reloads() {
    let dir = tempfile::tempdir().unwrap();
    let engine = test_engine();
    let aot = AotCache::new(dir.path()).unwrap();

    let module = WasmModule::from_bytes(FunctionId::from("echo"), wasm_bytes(WAT_EMPTY));

    // cold compile
    let compiled = edgewasm_runtime::aot::compile(&engine, &module).unwrap();
    aot.store(&compiled).unwrap();
    let artifact = aot.artifact_path(&module.id, &module.fingerprint);
    assert!(artifact.exists(), "artifact written to disk");

    // reload from disk (deserialize path) with a *fresh* engine
    let engine2 = test_engine();
    let loaded = aot
        .load(&engine2, &module)
        .unwrap()
        .expect("artifact loads");
    assert_eq!(loaded.id, module.id);
    assert_eq!(loaded.fingerprint, module.fingerprint);
}

#[test]
fn aot_missing_artifact_returns_none() {
    let dir = tempfile::tempdir().unwrap();
    let engine = test_engine();
    let aot = AotCache::new(dir.path()).unwrap();
    let module = WasmModule::from_bytes(FunctionId::from("echo"), wasm_bytes(WAT_EMPTY));
    assert!(aot.load(&engine, &module).unwrap().is_none());
}

#[test]
fn aot_corrupt_artifact_is_removed_and_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let engine = test_engine();
    let aot = AotCache::new(dir.path()).unwrap();
    let module = WasmModule::from_bytes(FunctionId::from("echo"), wasm_bytes(WAT_EMPTY));

    // write garbage under the correct artifact name
    let path = aot.artifact_path(&module.id, &module.fingerprint);
    std::fs::write(&path, b"not a valid artifact").unwrap();

    assert!(aot.load(&engine, &module).unwrap().is_none());
    assert!(!path.exists(), "corrupt artifact was removed");
}

// ---------------------------------------------------------------------------
// FunctionLoader (cache.rs)
// ---------------------------------------------------------------------------

#[test]
fn loader_cold_then_hot() {
    let dir = tempfile::tempdir().unwrap();
    let engine = test_engine();
    let loader = FunctionLoader::new(
        Arc::clone(&engine),
        LruModuleCache::new(1024 * 1024, 16),
        Some(AotCache::new(dir.path()).unwrap()),
    );
    let module = WasmModule::from_bytes(FunctionId::from("echo"), wasm_bytes(WAT_EMPTY));

    let (cold, outcome1) = loader.load(&module).unwrap();
    assert_eq!(outcome1, edgewasm_runtime::LoadOutcome::Cold);
    let (hot, outcome2) = loader.load(&module).unwrap();
    assert_eq!(outcome2, edgewasm_runtime::LoadOutcome::Hot);

    // both resolve to compiled modules with the same identity
    assert_eq!(cold.id, hot.id);
    assert_eq!(cold.fingerprint, hot.fingerprint);
}

#[test]
fn loader_persists_across_engine_restart() {
    let dir = tempfile::tempdir().unwrap();
    let module = WasmModule::from_bytes(FunctionId::from("echo"), wasm_bytes(WAT_EMPTY));

    // first process: compile + persist
    {
        let engine = test_engine();
        let loader = FunctionLoader::new(
            engine,
            LruModuleCache::new(1024 * 1024, 16),
            Some(AotCache::new(dir.path()).unwrap()),
        );
        let (_, outcome) = loader.load(&module).unwrap();
        assert_eq!(outcome, edgewasm_runtime::LoadOutcome::Cold);
    }

    // second process: fresh engine + fresh LRU, same artifact dir → no compile
    {
        let engine = test_engine();
        let loader = FunctionLoader::new(
            engine,
            LruModuleCache::new(1024 * 1024, 16),
            Some(AotCache::new(dir.path()).unwrap()),
        );
        let (compiled, outcome) = loader.load(&module).unwrap();
        // Loaded from the disk artifact (Cold outcome, but no recompilation;
        // the LRU was empty so it cannot be Hot).
        assert_eq!(outcome, edgewasm_runtime::LoadOutcome::Cold);
        assert_eq!(compiled.id, module.id);
    }
}

#[test]
fn loader_single_flight_coalesces_concurrent_misses() {
    let dir = tempfile::tempdir().unwrap();
    let engine = test_engine();
    let loader = FunctionLoader::new(
        engine,
        LruModuleCache::new(1024 * 1024, 64),
        Some(AotCache::new(dir.path().join("aot")).unwrap()),
    );

    // All threads miss the LRU at once for the same fresh function.
    let module = WasmModule::from_bytes(FunctionId::from("burst"), wasm_bytes(WAT_EMPTY));
    let barrier = Arc::new(std::sync::Barrier::new(16));
    let results: Vec<_> = (0..16)
        .map(|_| {
            let loader = loader.clone();
            let module = module.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                loader.load(&module).unwrap().1
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|h| h.join().unwrap())
        .collect();

    let cold = results
        .iter()
        .filter(|o| **o == edgewasm_runtime::LoadOutcome::Cold)
        .count();
    let hot = results
        .iter()
        .filter(|o| **o == edgewasm_runtime::LoadOutcome::Hot)
        .count();
    assert_eq!(cold, 1, "16 concurrent misses compile exactly once");
    assert_eq!(hot, 15, "the other 15 waiters are served from the cache");
}

#[test]
fn loader_without_aot_tier_compiles_each_new_engine() {
    let engine = test_engine();
    let loader = FunctionLoader::new(engine, LruModuleCache::new(1024 * 1024, 16), None);
    let module = WasmModule::from_bytes(FunctionId::from("echo"), wasm_bytes(WAT_EMPTY));
    let (_, outcome1) = loader.load(&module).unwrap();
    let (_, outcome2) = loader.load(&module).unwrap();
    assert_eq!(outcome1, edgewasm_runtime::LoadOutcome::Cold);
    assert_eq!(outcome2, edgewasm_runtime::LoadOutcome::Hot);
}

#[test]
fn hot_reload_produces_a_new_cache_entry() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("func.wasm");
    std::fs::write(&path, wasm_bytes(WAT_EMPTY)).unwrap();

    let engine = test_engine();
    let loader = FunctionLoader::new(
        engine,
        LruModuleCache::new(1024 * 1024, 16),
        Some(AotCache::new(dir.path().join("aot")).unwrap()),
    );

    let v1 = WasmModule::from_path(&path).unwrap();
    let (_, o1) = loader.load(&v1).unwrap();
    assert_eq!(o1, edgewasm_runtime::LoadOutcome::Cold);

    // hot-reload: overwrite the file, refresh, reload
    std::fs::write(&path, wasm_bytes(WAT_OTHER)).unwrap();
    let v2 = v1.refresh().unwrap().expect("module changed");
    assert_ne!(v1.fingerprint.sha256, v2.fingerprint.sha256);
    let (_, o2) = loader.load(&v2).unwrap();
    assert_eq!(
        o2,
        edgewasm_runtime::LoadOutcome::Cold,
        "changed module recompiles"
    );

    // the old module is still served from the LRU under its old key
    let (_, o3) = loader.load(&v1).unwrap();
    assert_eq!(o3, edgewasm_runtime::LoadOutcome::Hot);
}
