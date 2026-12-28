//! WAT-driven sandbox tests.
//!
//! The sandbox is exercised with hand-written WAT modules (compiled via the
//! `wat` crate), so this suite runs without any external wasm toolchain:
//! `cargo test -p edgewasm-runtime`.
//!
//! Coverage:
//! * stdout capture → response body
//! * stdin bridging → request body
//! * `proc_exit` code mapping (0 and non-zero)
//! * epoch watchdog killing an infinite loop
//! * fuel budget killing an infinite loop
//! * 64 KiB-page memory cap trapping a memory bomb
//! * module reuse (the zero-recompile hot path)
//! * active-sandbox gauge returns to zero

use edgewasm_core::types::{FunctionId, InvocationRequest, InvocationResponse};
use edgewasm_runtime::config::RuntimeLimits;
use edgewasm_runtime::{Error, RuntimeEngine, RuntimeMetrics, Sandbox};
use prometheus::Registry;
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn request(method: &str, body: &[u8]) -> InvocationRequest {
    InvocationRequest {
        func_id: FunctionId::from("test"),
        method: method.to_owned(),
        path: "/api/v1/functions/test".to_owned(),
        query: None,
        headers: std::collections::HashMap::new(),
        body: body.to_vec(),
    }
}

struct TestSandbox {
    engine: Arc<RuntimeEngine>,
    sandbox: Sandbox,
    metrics: Arc<RuntimeMetrics>,
}

fn build(limits: RuntimeLimits) -> TestSandbox {
    let engine = Arc::new(RuntimeEngine::new(limits).expect("engine builds"));
    let metrics = RuntimeMetrics::register(Registry::new()).expect("metrics register");
    let sandbox = Sandbox::new(Arc::clone(&engine), Arc::clone(&metrics));
    TestSandbox {
        engine,
        sandbox,
        metrics,
    }
}

async fn run(ts: &TestSandbox, wat: &str, body: &[u8]) -> Result<InvocationResponse, Error> {
    let wasm = wat::parse_str(wat).expect("WAT parses");
    let module = ts.engine.compile(&wasm).expect("module compiles");
    ts.sandbox
        .execute(&module, request("POST", body), true)
        .await
}

/// Echo module: writes a fixed string to stdout.
const WAT_ECHO: &str = r#"
(module
  (import "wasi_snapshot_preview1" "fd_write"
    (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 16) "hello from wasm")
  (func (export "_start")
    (i32.store (i32.const 0) (i32.const 16))
    (i32.store (i32.const 4) (i32.const 15))
    (drop (call $fd_write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))
  )
)
"#;

/// Stdin → stdout bridge.
const WAT_STDIN_ECHO: &str = r#"
(module
  (import "wasi_snapshot_preview1" "fd_read"
    (func $fd_read (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write"
    (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (func (export "_start")
    (i32.store (i32.const 0) (i32.const 64))
    (i32.store (i32.const 4) (i32.const 4096))
    (drop (call $fd_read (i32.const 0) (i32.const 0) (i32.const 1) (i32.const 8)))
    (i32.store (i32.const 16) (i32.const 64))
    (i32.store (i32.const 20) (i32.load (i32.const 8)))
    (drop (call $fd_write (i32.const 1) (i32.const 16) (i32.const 1) (i32.const 24)))
  )
)
"#;

/// Unbounded busy loop.
const WAT_INFINITE_LOOP: &str = r#"
(module
  (func (export "_start")
    (loop $l (br $l)))
)
"#;

/// Grows memory far beyond any sane cap (initial 1 page).
const WAT_MEMORY_BOMB: &str = r#"
(module
  (import "wasi_snapshot_preview1" "proc_exit"
    (func $exit (param i32)))
  (memory (export "memory") 1 1000)
  (func (export "_start")
    (drop (memory.grow (i32.const 500)))
    (call $exit (i32.const 0)))
)
"#;

/// Explicit non-zero exit.
const WAT_EXIT_7: &str = r#"
(module
  (import "wasi_snapshot_preview1" "proc_exit"
    (func $exit (param i32)))
  (func (export "_start") (call $exit (i32.const 7)))
)
"#;

/// Explicit zero exit (success path via proc_exit).
const WAT_EXIT_0: &str = r#"
(module
  (import "wasi_snapshot_preview1" "proc_exit"
    (func $exit (param i32)))
  (func (export "_start") (call $exit (i32.const 0)))
)
"#;

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stdout_becomes_response_body() {
    let ts = build(RuntimeLimits::default());
    let resp = run(&ts, WAT_ECHO, b"").await.expect("echo runs");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"hello from wasm");
    assert_eq!(resp.stderr, [] as [u8; 0]);
    assert!(resp.cold_start, "first execution is a cold start");
}

#[tokio::test]
async fn stdin_is_bridged_to_request_body() {
    let ts = build(RuntimeLimits::default());
    let resp = run(&ts, WAT_STDIN_ECHO, b"ping").await.expect("echo runs");
    assert_eq!(resp.body, b"ping");
}

#[tokio::test]
async fn proc_exit_zero_is_success() {
    let ts = build(RuntimeLimits::default());
    let resp = run(&ts, WAT_EXIT_0, b"").await.expect("exit(0) succeeds");
    assert_eq!(resp.status, 200);
}

#[tokio::test]
async fn proc_exit_nonzero_is_an_error() {
    let ts = build(RuntimeLimits::default());
    let err = run(&ts, WAT_EXIT_7, b"").await.expect_err("exit(7) fails");
    match err {
        Error::NonZeroExit { exit_code, .. } => assert_eq!(exit_code, 7),
        other => panic!("expected NonZeroExit, got {other:?}"),
    }
    assert_eq!(err.code(), "non_zero_exit");
    assert_eq!(err.http_status(), 502);
}

#[tokio::test]
async fn epoch_watchdog_kills_infinite_loop() {
    let limits = RuntimeLimits {
        epoch_ms: Some(5),
        timeout_ms: 300,
        ..RuntimeLimits::default()
    };
    let ts = build(limits);
    let t0 = std::time::Instant::now();
    let err = run(&ts, WAT_INFINITE_LOOP, b"")
        .await
        .expect_err("loop is killed");
    let elapsed = t0.elapsed();

    assert_eq!(err.code(), "invocation_interrupted");
    assert_eq!(err.http_status(), 504);
    assert!(
        elapsed.as_millis() < 2_000,
        "watchdog took too long: {elapsed:?}"
    );
}

#[tokio::test]
async fn fuel_budget_kills_infinite_loop() {
    let limits = RuntimeLimits {
        epoch_ms: None,
        fuel: Some(50_000),
        timeout_ms: 500,
        ..RuntimeLimits::default()
    };
    let ts = build(limits);
    let t0 = std::time::Instant::now();
    let err = run(&ts, WAT_INFINITE_LOOP, b"")
        .await
        .expect_err("loop is killed");
    let elapsed = t0.elapsed();

    assert_eq!(err.code(), "invocation_timeout");
    assert_eq!(err.http_status(), 504);
    assert!(
        elapsed.as_millis() < 2_000,
        "fuel kill took too long: {elapsed:?}"
    );
}

#[tokio::test]
async fn memory_cap_traps_memory_bomb() {
    // 2 pages = 128 KiB — the bomb's initial 1 page fits, the 500-page grow
    // does not, and `trap_on_grow_failure` turns the refusal into a trap.
    let limits = RuntimeLimits {
        max_memory_bytes: 128 * 1024,
        trap_on_grow_failure: true,
        ..RuntimeLimits::default()
    };
    let ts = build(limits);
    let err = run(&ts, WAT_MEMORY_BOMB, b"")
        .await
        .expect_err("bomb is capped");

    match &err {
        Error::MemoryLimitExceeded(_) => {}
        other => panic!("expected MemoryLimitExceeded, got {other:?}"),
    }
    assert_eq!(err.code(), "memory_limit_exceeded");
    assert_eq!(err.http_status(), 500);
}

#[tokio::test]
async fn module_is_reusable_across_invocations() {
    let ts = build(RuntimeLimits::default());
    let wasm = wat::parse_str(WAT_ECHO).expect("WAT parses");
    let module = ts.engine.compile(&wasm).expect("module compiles");

    let first = ts
        .sandbox
        .execute(&module, request("GET", b""), true)
        .await
        .expect("first invocation");
    let second = ts
        .sandbox
        .execute(&module, request("GET", b""), false)
        .await
        .expect("second invocation");

    assert_eq!(first.body, b"hello from wasm");
    assert_eq!(second.body, b"hello from wasm");
    assert!(first.cold_start);
    assert!(!second.cold_start);
}

#[tokio::test]
async fn active_sandbox_gauge_returns_to_zero() {
    let ts = build(RuntimeLimits::default());
    let _ = run(&ts, WAT_ECHO, b"").await.expect("runs");
    // After the invocation completes (guard dropped), the gauge must be 0.
    let value = ts.metrics.active_sandboxes.get();
    assert_eq!(value, 0, "active sandboxes leaked");
}

#[tokio::test]
async fn invocations_are_recorded() {
    let ts = build(RuntimeLimits::default());
    let _ = run(&ts, WAT_ECHO, b"").await.expect("runs");
    let counter = ts.metrics.invocations.with_label_values(&["test", "200"]);
    assert_eq!(counter.get(), 1);
}

/// Two-iovec `fd_write` must write BOTH buffers (regression test for the
/// vendored wasmtime-wasi patch; upstream 47.0.3 wrote only the first
/// non-empty iovec — see vendor/wasmtime-wasi/PATCH.md).
#[tokio::test]
async fn multi_iovec_stdout_is_fully_written() {
    let ts = build(RuntimeLimits::default());
    let resp = run(
        &ts,
        r#"(module
          (import "wasi_snapshot_preview1" "fd_write"
            (func $write (param i32 i32 i32 i32) (result i32)))
          (memory (export "memory") 1)
          (data (i32.const 16) "hello ")
          (data (i32.const 32) "world")
          (func (export "_start")
            (i32.store (i32.const 0) (i32.const 16))
            (i32.store (i32.const 4) (i32.const 6))
            (i32.store (i32.const 8) (i32.const 32))
            (i32.store (i32.const 12) (i32.const 5))
            (drop (call $write (i32.const 1) (i32.const 0) (i32.const 2) (i32.const 64)))
          )
        )"#,
        b"",
    )
    .await
    .expect("runs");
    assert_eq!(resp.body, b"hello world");
}

/// Two-iovec `fd_read` must fill BOTH buffers in order (same regression
/// target as the write test, on the stdin side).
#[tokio::test]
async fn multi_iovec_stdin_read_fills_all_buffers() {
    let ts = build(RuntimeLimits::default());
    let resp = run(
        &ts,
        r#"(module
          (import "wasi_snapshot_preview1" "fd_read"
            (func $read (param i32 i32 i32 i32) (result i32)))
          (import "wasi_snapshot_preview1" "fd_write"
            (func $write (param i32 i32 i32 i32) (result i32)))
          (memory (export "memory") 1)
          (func (export "_start")
            ;; iov0 = {64, 3}, iov1 = {80, 3}
            (i32.store (i32.const 0) (i32.const 64))
            (i32.store (i32.const 4) (i32.const 3))
            (i32.store (i32.const 8) (i32.const 80))
            (i32.store (i32.const 12) (i32.const 3))
            (drop (call $read (i32.const 0) (i32.const 0) (i32.const 2) (i32.const 16)))
            ;; echo both buffers back, in order
            (i32.store (i32.const 0) (i32.const 64))
            (i32.store (i32.const 4) (i32.const 3))
            (drop (call $write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 16)))
            (i32.store (i32.const 0) (i32.const 80))
            (i32.store (i32.const 4) (i32.const 3))
            (drop (call $write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 16)))
          )
        )"#,
        b"abcdef",
    )
    .await
    .expect("runs");
    assert_eq!(resp.body, b"abcdef");
}
