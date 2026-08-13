//! Deterministic robustness test: feed the sandbox random-but-valid WASM
//! modules (wasm-smith) and assert the host never panics and never hangs.
//!
//! Every outcome for the module is legal: success, validation failure,
//! instantiation failure, memory-cap trap, epoch deadline kill. The
//! invariant under test is about the **host**: the engine stays usable, no
//! iteration exceeds its time budget, and the active-sandbox gauge returns
//! to zero. Seeds are fixed, so any failure is reproducible.
//!
//! Run: `cargo test -p edgewasm-runtime --test fuzz` (no wasm toolchain
//! needed; wasm-smith generates the modules in-process).

use arbitrary::Unstructured;
use edgewasm_core::types::{FunctionId, InvocationRequest};
use edgewasm_runtime::config::RuntimeLimits;
use edgewasm_runtime::{RuntimeEngine, RuntimeMetrics, Sandbox};
use prometheus::Registry;
use std::sync::Arc;
use std::time::Duration;
use wasm_smith::{Config, Module};

/// Number of generated modules per run.
const ITERATIONS: u32 = 150;
/// Budget per iteration, covering compile **and** execution. The epoch
/// watchdog bounds execution at 500 ms; this bounds pathological compiles.
const PER_ITERATION_TIMEOUT: Duration = Duration::from_secs(20);

fn request() -> InvocationRequest {
    InvocationRequest {
        func_id: FunctionId::from("fuzz"),
        method: "POST".to_owned(),
        path: "/api/v1/functions/fuzz".to_owned(),
        query: None,
        headers: std::collections::HashMap::new(),
        body: b"{\"values\":[1,2,3]}".to_vec(),
    }
}

fn build() -> (Arc<RuntimeEngine>, Arc<RuntimeMetrics>, Sandbox) {
    let engine = Arc::new(RuntimeEngine::new(RuntimeLimits::default()).expect("engine builds"));
    let metrics = RuntimeMetrics::register(Registry::new()).expect("metrics register");
    let sandbox = Sandbox::new(Arc::clone(&engine), Arc::clone(&metrics));
    (engine, metrics, sandbox)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn random_modules_never_break_the_host() {
    let (engine, metrics, sandbox) = build();
    let mut ok = 0u32;
    let mut compile_fail = 0u32;
    let mut execute_fail = 0u32;

    for i in 0..ITERATIONS {
        // deterministic driver bytes per iteration, so a failure reproduces
        let seed = 0x00C0_FFEE_u64 ^ u64::from(i);
        let mut driver = [0u8; 64];
        driver[..8].copy_from_slice(&seed.to_le_bytes());
        driver[8..12].copy_from_slice(&i.to_le_bytes());
        let mut u = Unstructured::new(&driver);
        let Ok(module) = Module::new(Config::default(), &mut u) else {
            continue; // generator config rejected; not a host failure
        };
        let wasm = module.to_bytes();

        let outcome = tokio::time::timeout(PER_ITERATION_TIMEOUT, async {
            match engine.compile(&wasm) {
                Ok(compiled) => match sandbox.execute(&compiled, request(), true).await {
                    Ok(_) => ok += 1,
                    Err(_) => execute_fail += 1, // trap, cap, deadline: all legal
                },
                Err(_) => compile_fail += 1, // validation failure: legal
            }
        })
        .await;

        assert!(
            outcome.is_ok(),
            "iteration {i} (seed {seed:#x}, {} bytes) exceeded {PER_ITERATION_TIMEOUT:?}: \
             the host hung on a generated module",
            wasm.len()
        );
    }

    // The gauge must be back at zero: no leaked in-flight sandbox.
    assert_eq!(
        metrics.active_sandboxes.get(),
        0,
        "active-sandbox gauge leaked across fuzz iterations"
    );

    eprintln!(
        "fuzz: {ITERATIONS} modules -> {ok} executed ok, {compile_fail} rejected at compile, \
         {execute_fail} killed in sandbox (legal outcomes), 0 hangs"
    );
}
