//! Tests for the gateway's `FunctionRegistry` (scan/upload/delete/refresh).

use edgewasm_core::types::FunctionId;
use edgewasm_gateway::FunctionRegistry;
use edgewasm_runtime::{FunctionLoader, LoadOutcome, LruModuleCache, RuntimeEngine, RuntimeLimits};
use std::sync::Arc;

/// Minimal valid wasm (compiles via wasmtime).
const WAT_EMPTY: &str = r#"(module (func (export "nop")))"#;
const WAT_OTHER: &str = r#"(module (func (export "nop2")))"#;

fn wasm_bytes(wat: &str) -> Vec<u8> {
    wat::parse_str(wat).expect("WAT parses")
}

/// Build a registry over a fresh temp dir with an in-memory loader.
fn registry(dir: &tempfile::TempDir) -> FunctionRegistry {
    let engine = Arc::new(RuntimeEngine::new(RuntimeLimits::default()).expect("engine builds"));
    let loader = FunctionLoader::new(engine, LruModuleCache::new(1024 * 1024, 16), None);
    FunctionRegistry::new(dir.path(), loader)
}

fn write_wasm(dir: &tempfile::TempDir, id: &str, bytes: &[u8]) -> std::path::PathBuf {
    let path = dir.path().join(format!("{id}.wasm"));
    std::fs::write(&path, bytes).expect("write module");
    path
}

#[test]
fn scan_discovers_wasm_files_sorted() {
    let dir = tempfile::tempdir().unwrap();
    write_wasm(&dir, "b-fn", &wasm_bytes(WAT_EMPTY));
    write_wasm(&dir, "a-fn", &wasm_bytes(WAT_EMPTY));
    // a non-wasm file must be ignored
    std::fs::write(dir.path().join("notes.txt"), b"not a module").unwrap();

    let reg = registry(&dir);
    let found = reg.scan().unwrap();
    assert_eq!(found, 2);

    let ids: Vec<String> = reg.list().iter().map(|f| f.as_str().to_owned()).collect();
    assert_eq!(ids, vec!["a-fn".to_owned(), "b-fn".to_owned()]);
}

#[test]
fn scan_creates_missing_directory() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(&dir);
    let found = reg.scan().unwrap();
    assert_eq!(found, 0);
    assert!(reg.modules_dir().is_dir());
}

#[test]
fn resolve_unknown_function_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(&dir);
    reg.scan().unwrap();
    match reg.resolve(&FunctionId::from("nope")) {
        Err(err) => {
            assert_eq!(err.code(), "function_not_found");
            assert_eq!(err.http_status(), 404);
        }
        Ok(_) => panic!("unknown function must not resolve"),
    }
}

#[test]
fn upload_deploys_and_resolves() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(&dir);
    reg.scan().unwrap();

    reg.upload(&FunctionId::from("echo"), &wasm_bytes(WAT_EMPTY))
        .unwrap();
    assert!(reg.modules_dir().join("echo.wasm").is_file());

    let (compiled, outcome) = reg.resolve(&FunctionId::from("echo")).unwrap();
    assert_eq!(outcome, LoadOutcome::Cold);
    assert_eq!(compiled.id.as_str(), "echo");
}

#[test]
fn delete_unloads_and_evicts_from_cache() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(&dir);
    reg.scan().unwrap();
    let id = FunctionId::from("echo");

    reg.upload(&id, &wasm_bytes(WAT_EMPTY)).unwrap();
    // warm the in-memory cache
    let _ = reg.resolve(&id).unwrap();
    assert!(reg.delete(&id).unwrap(), "function existed");
    assert!(!reg.modules_dir().join("echo.wasm").exists());

    match reg.resolve(&id) {
        Err(err) => assert_eq!(err.code(), "function_not_found"),
        Ok(_) => panic!("unloaded function must not resolve"),
    }

    // deleting again reports not-present
    assert!(!reg.delete(&id).unwrap());
}

#[test]
fn refresh_detects_file_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_wasm(&dir, "func", &wasm_bytes(WAT_EMPTY));
    let reg = registry(&dir);
    reg.scan().unwrap();
    let before = reg.get(&FunctionId::from("func")).unwrap();

    // unchanged
    assert_eq!(reg.refresh().unwrap(), 0);

    // overwrite with different bytecode
    std::fs::write(&path, wasm_bytes(WAT_OTHER)).unwrap();
    assert_eq!(reg.refresh().unwrap(), 1);

    let after = reg.get(&FunctionId::from("func")).unwrap();
    assert_ne!(before.fingerprint.sha256, after.fingerprint.sha256);
}

#[test]
fn upload_rejects_unsafe_ids() {
    let dir = tempfile::tempdir().unwrap();
    let reg = registry(&dir);
    reg.scan().unwrap();
    for bad in ["..", "a/b", "a\\b", "a b", ""] {
        let err = reg
            .upload(&FunctionId::from(bad), &wasm_bytes(WAT_EMPTY))
            .expect_err("unsafe id must be rejected");
        assert_eq!(err.code(), "internal_error", "id {bad:?} not rejected");
    }
}
