//! The per-invocation sandbox.
//!
//! One [`Sandbox`] serves every invocation of every function: it creates a
//! fresh async [`Store`] per request (with a fresh limiter and WASI context),
//! applies the execution budget (epoch deadline or fuel), runs `_start` under
//! a wall-clock [`tokio::time::timeout`], captures stdout/stderr, and maps
//! every outcome onto the canonical error taxonomy.
//!
//! Guarantees provided by this module:
//! * **Termination**: epoch interruption (primary) or fuel exhaustion always
//!   halts execution; the outer timeout is belt-and-braces.
//! * **Isolation**: no host file descriptors, no preopened dirs, no inherited
//!   env — only what [`crate::wasi`] injects.
//! * **Determinism**: limit failures are classified via the limiter's recorded
//!   [`LimitKind`], not by parsing error strings (strings are only a fallback).

use crate::config::ExecutionBudget;
use crate::engine::RuntimeEngine;
use crate::error::{Error, Result, internal};
use crate::limiter::{LimitKind, SandboxLimiter};
use crate::metrics::RuntimeMetrics;
use crate::wasi::{SandboxWasi, build_wasi};
use edgewasm_core::types::{FunctionId, InvocationRequest, InvocationResponse};
use std::sync::Arc;
use std::time::Instant;
use wasmtime::{Linker, Module, Store};
use wasmtime_wasi::I32Exit;
use wasmtime_wasi::p2::pipe::MemoryOutputPipe;

/// Store-local state projected into WASI host functions and the limiter.
struct SandboxData {
    wasi: wasmtime_wasi::p1::WasiP1Ctx,
    limiter: SandboxLimiter,
    /// Set by our `proc_exit` intercept (wasmtime-wasi 47 p1 does not expose
    /// the exit code through the error chain).
    exit_code: Option<i32>,
}

/// Executes compiled modules inside resource- and time-bounded sandboxes.
#[derive(Clone)]
pub struct Sandbox {
    engine: Arc<RuntimeEngine>,
    metrics: Arc<RuntimeMetrics>,
}

impl Sandbox {
    /// Build a sandbox around a shared engine and metric set.
    #[must_use]
    pub fn new(engine: Arc<RuntimeEngine>, metrics: Arc<RuntimeMetrics>) -> Self {
        Self { engine, metrics }
    }

    /// Execute a compiled module with the given request.
    ///
    /// * `module` — an already-compiled wasmtime module (from the LRU cache on
    ///   the hot path; zero recompilation here).
    /// * `cold_start` — hints whether the module was freshly compiled; when
    ///   `true` the instantiation cost is recorded into
    ///   `edgewasm_cold_start_duration_ns`.
    ///
    /// # Errors
    ///
    /// Returns a [`Error`] mapped from the wasmtime outcome: `NonZeroExit`,
    /// `Interrupted`, `Timeout`, `MemoryLimitExceeded`, `ResourceLimit`, or
    /// `Internal` for unexpected traps.
    #[allow(clippy::too_many_lines)] // linear orchestration; readability over splitting
    pub async fn execute(
        &self,
        module: &Module,
        req: InvocationRequest,
        cold_start: bool,
    ) -> Result<InvocationResponse> {
        let func_id = req.func_id.clone();
        let t0 = Instant::now();
        let limits = self.engine.limits();
        let _active = self.metrics.active_sandbox_guard();

        // ---- 1. Build the WASI context and the resource limiter -----------
        let SandboxWasi {
            wasi,
            stdout,
            stderr,
        } = build_wasi(&req, limits);
        let limiter = SandboxLimiter::from_limits(limits);
        let mut store = Store::new(
            self.engine.engine(),
            SandboxData {
                wasi,
                limiter,
                exit_code: None,
            },
        );
        store.limiter(|data: &mut SandboxData| &mut data.limiter);

        // ---- 2. Apply the execution budget --------------------------------
        match limits.execution_budget()? {
            ExecutionBudget::Epoch { interval_ms } => {
                // Approximate the wall-clock budget in epoch ticks.
                let ticks = (limits.timeout_ms / interval_ms).max(1);
                store.set_epoch_deadline(ticks);
            }
            ExecutionBudget::Fuel { units } => {
                store.set_fuel(units).map_err(internal)?;
            }
            ExecutionBudget::Disabled => {}
        }

        // ---- 3. Link and instantiate --------------------------------------
        let mut linker = Linker::new(self.engine.engine());
        wasmtime_wasi::p1::add_to_linker_async(&mut linker, |data: &mut SandboxData| {
            &mut data.wasi
        })
        .map_err(internal)?;

        // Intercept `proc_exit` so the module's exit code is captured in the
        // store data (wasmtime-wasi 47 p1 surfaces it as a bare
        // `Trap::Interrupt` with no recoverable code). This keeps the exit
        // contract deterministic and distinguishable from epoch interruption.
        linker.allow_shadowing(true);
        linker
            .func_wrap(
                "wasi_snapshot_preview1",
                "proc_exit",
                |mut caller: wasmtime::Caller<'_, SandboxData>,
                 code: i32|
                 -> Result<(), wasmtime::Error> {
                    caller.data_mut().exit_code = Some(code);
                    Err(wasmtime::Error::msg("proc_exit"))
                },
            )
            .map_err(internal)?;

        let instantiate_t = Instant::now();
        let instance = match tokio::time::timeout(
            limits.timeout(),
            linker.instantiate_async(&mut store, module),
        )
        .await
        {
            Ok(Ok(instance)) => instance,
            Ok(Err(e)) => {
                let (status, err) = classify_failure(&e, &store, func_id.as_str());
                return self.finish(
                    &func_id,
                    t0,
                    status,
                    err,
                    &stdout,
                    &stderr,
                    measure_cold_start(instantiate_t, cold_start),
                    0,
                );
            }
            Err(_) => {
                return self.finish(
                    &func_id,
                    t0,
                    504,
                    Some(Error::Timeout(func_id.to_string())),
                    &stdout,
                    &stderr,
                    measure_cold_start(instantiate_t, cold_start),
                    0,
                );
            }
        };

        // Cold-start cost = compile + instantiate only, measured *before* the
        // function body runs (execution is tracked separately).
        let cold_start_ns = measure_cold_start(instantiate_t, cold_start);

        // Peak linear memory of this sandbox, for the memory metric.
        let memory_bytes = instance
            .get_memory(&mut store, "memory")
            .map_or(0, |m| m.data_size(&store));

        // ---- 4. Run `_start` under the wall-clock envelope ----------------
        let start = instance
            .get_typed_func::<(), ()>(&mut store, "_start")
            .map_err(internal)?;

        let call = tokio::time::timeout(limits.timeout(), start.call_async(&mut store, ())).await;
        let (status, err) = match call {
            Ok(Ok(())) => (200, None),
            Ok(Err(e)) => classify_failure(&e, &store, func_id.as_str()),
            Err(_) => (504, Some(Error::Timeout(func_id.to_string()))),
        };

        self.finish(
            &func_id,
            t0,
            status,
            err,
            &stdout,
            &stderr,
            cold_start_ns,
            memory_bytes,
        )
    }

    /// Record metrics and assemble the response or propagate the failure.
    #[allow(clippy::too_many_arguments)]
    fn finish(
        &self,
        func_id: &FunctionId,
        t0: Instant,
        status: u16,
        err: Option<Error>,
        stdout: &MemoryOutputPipe,
        stderr: &MemoryOutputPipe,
        cold_start_ns: Option<u64>,
        memory_bytes: usize,
    ) -> Result<InvocationResponse> {
        let execution_duration = t0.elapsed();

        self.metrics.record_invocation(
            func_id.as_str(),
            status,
            cold_start_ns,
            execution_duration.as_secs_f64() * 1_000.0,
            memory_bytes,
        );

        if let Some(err) = err {
            return Err(err);
        }

        Ok(InvocationResponse {
            func_id: func_id.clone(),
            status,
            body: stdout.contents().to_vec(),
            stderr: stderr.contents().to_vec(),
            execution_duration,
            cold_start: cold_start_ns.is_some(),
        })
    }
}

/// Map a wasmtime execution failure onto `(http_status, Error)`.
///
/// Classification order:
/// 1. explicit WASI `proc_exit` ([`I32Exit`]) — the module's own exit code;
/// 2. a recorded limiter refusal ([`LimitKind`]) — deterministic limits;
/// 3. watchdog traps: epoch interruption → [`Error::Interrupted`],
///    fuel exhaustion → [`Error::Timeout`];
/// 4. message fallback for anything else memory-related;
/// 5. any remaining wasm trap (OOB, `unreachable`, …) → internal/502.
fn classify_failure(
    err: &wasmtime::Error,
    store: &Store<SandboxData>,
    func_id: &str,
) -> (u16, Option<Error>) {
    // 1. the module's own exit code (our proc_exit intercept, then the
    //    I32Exit chain as a fallback for other runtimes).
    if let Some(code) = store.data().exit_code.or_else(|| exit_code_from(err)) {
        if code == 0 {
            return (200, None);
        }
        return (
            502,
            Some(Error::NonZeroExit {
                name: func_id.to_owned(),
                exit_code: code,
            }),
        );
    }

    // 2. a recorded limiter refusal — deterministic limit enforcement.
    match store.data().limiter.failed_kind() {
        LimitKind::Memory => {
            return (500, Some(Error::MemoryLimitExceeded(func_id.to_owned())));
        }
        LimitKind::Table => {
            return (500, Some(Error::ResourceLimit(func_id.to_owned())));
        }
        LimitKind::None => {}
    }

    // 3. watchdog / trap variants. `err.to_string()` only renders the wasm
    //    backtrace, so match on the downcast root-cause `Trap` instead.
    if let Some(trap) = err.root_cause().downcast_ref::<wasmtime::Trap>() {
        match trap {
            wasmtime::Trap::Interrupt => {
                return (504, Some(Error::Interrupted(func_id.to_owned())));
            }
            wasmtime::Trap::OutOfFuel => {
                return (504, Some(Error::Timeout(func_id.to_owned())));
            }
            wasmtime::Trap::MemoryOutOfBounds | wasmtime::Trap::AllocationTooLarge => {
                return (500, Some(Error::MemoryLimitExceeded(func_id.to_owned())));
            }
            wasmtime::Trap::TableOutOfBounds | wasmtime::Trap::StackOverflow => {
                return (500, Some(Error::ResourceLimit(func_id.to_owned())));
            }
            _ => {}
        }
    }

    // 4. message fallback for anything not covered above.
    let msg = err.to_string().to_ascii_lowercase();
    if msg.contains("epoch") || msg.contains("interrupt") {
        (504, Some(Error::Interrupted(func_id.to_owned())))
    } else if msg.contains("fuel") {
        (504, Some(Error::Timeout(func_id.to_owned())))
    } else if msg.contains("memory") {
        (500, Some(Error::MemoryLimitExceeded(func_id.to_owned())))
    } else if msg.contains("instance") || msg.contains("table") {
        (500, Some(Error::ResourceLimit(func_id.to_owned())))
    } else {
        (502, Some(internal(err)))
    }
}

/// Measure the cold-start cost (compile + instantiate) when requested.
fn measure_cold_start(instantiate_t: Instant, cold_start: bool) -> Option<u64> {
    if cold_start {
        Some(u64::try_from(instantiate_t.elapsed().as_nanos()).unwrap_or(u64::MAX))
    } else {
        None
    }
}

/// Extract the exit code from a WASI `proc_exit` trap, if any.
fn exit_code_from(err: &wasmtime::Error) -> Option<i32> {
    if let Some(exit) = err.downcast_ref::<I32Exit>() {
        return Some(exit.0);
    }
    err.root_cause()
        .downcast_ref::<I32Exit>()
        .map(|exit| exit.0)
}
