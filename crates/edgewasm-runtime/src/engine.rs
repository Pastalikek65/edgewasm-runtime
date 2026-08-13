//! The runtime engine: owns the wasmtime [`Engine`] and the epoch watchdog.
//!
//! A single engine is shared by the whole process (one `wasmtime::Engine`
//! instance), which keeps the base RSS footprint small and lets all compiled
//! modules share code generation caches.

use crate::config::{ExecutionBudget, RuntimeLimits};
use crate::error::{Error, Result, internal};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;
use wasmtime::{Config, Engine, Module};

/// Process-wide WASM execution engine with an optional epoch watchdog.
pub struct RuntimeEngine {
    inner: Engine,
    limits: Arc<RuntimeLimits>,
    // Held for its `Drop` impl: dropping the ticker stops the watchdog thread.
    // Never read directly.
    #[allow(dead_code)]
    epoch_ticker: Option<EpochTicker>,
}

impl RuntimeEngine {
    /// Build an engine from validated limits.
    ///
    /// * Async execution is unconditional in wasmtime 47 (`async_support` is
    ///   deprecated and a no-op), so sandbox executions use `call_async` and
    ///   gateway worker threads are never blocked by running functions.
    /// * epochs or fuel are enabled per [`ExecutionBudget`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::Internal`] when the limits are invalid or the
    /// wasmtime engine cannot be constructed.
    pub fn new(limits: RuntimeLimits) -> Result<Self> {
        limits.validate()?;

        let mut cfg = Config::new();
        cfg.max_wasm_stack(limits.max_wasm_stack);

        let budget = limits.execution_budget()?;
        match budget {
            ExecutionBudget::Epoch { .. } => {
                cfg.epoch_interruption(true);
            }
            ExecutionBudget::Fuel { .. } => {
                cfg.consume_fuel(true);
            }
            ExecutionBudget::Disabled => {}
        }

        let inner = Engine::new(&cfg).map_err(internal)?;
        let epoch_ticker = match budget {
            ExecutionBudget::Epoch { interval_ms } => Some(EpochTicker::start(&inner, interval_ms)),
            _ => None,
        };

        Ok(Self {
            inner,
            limits: Arc::new(limits),
            epoch_ticker,
        })
    }

    /// The wrapped wasmtime engine.
    #[must_use]
    pub fn engine(&self) -> &Engine {
        &self.inner
    }

    /// The limits governing every invocation executed on this engine.
    #[must_use]
    pub fn limits(&self) -> &RuntimeLimits {
        &self.limits
    }

    /// Compile wasm bytecode into a native-code module (JIT/AOT).
    ///
    /// On the hot path modules come from the LRU cache pre-compiled, so this
    /// is only called on a cache miss (see `docs/PLAN.md` STEP 3).
    ///
    /// # Errors
    ///
    /// Returns [`Error::CompileFailed`] when the bytecode is malformed or
    /// unsupported by the engine.
    pub fn compile(&self, wasm: &[u8]) -> Result<Module> {
        Module::new(&self.inner, wasm).map_err(|e| Error::CompileFailed {
            name: "<anonymous>".into(),
            source: anyhow::anyhow!("{e}"),
        })
    }
}

/// Background thread that bumps the engine epoch on a fixed cadence.
///
/// Wasmtime's epoch mechanism is *cooperative*: with
/// `Config::epoch_interruption(true)` every store that sets a deadline is
/// interrupted once the engine epoch passes it. The ticker runs on a plain
/// `std::thread` so it is never starved by the async executor — it can always
/// kill a runaway module.
struct EpochTicker {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl EpochTicker {
    fn start(engine: &Engine, interval_ms: u64) -> Self {
        let engine = engine.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let ticker_stop = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("edgewasm-epoch".into())
            .spawn(move || {
                while !ticker_stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(interval_ms));
                    engine.increment_epoch();
                }
            })
            .expect("failed to spawn epoch watchdog thread");
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for EpochTicker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_constructs_with_epoch_budget() {
        let limits = RuntimeLimits::default();
        let engine = RuntimeEngine::new(limits).expect("engine builds");
        assert_eq!(
            engine.limits().execution_budget().unwrap(),
            ExecutionBudget::Epoch {
                interval_ms: crate::config::DEFAULT_EPOCH_MS
            }
        );
    }

    #[test]
    fn engine_rejects_epoch_and_fuel_together() {
        let limits = RuntimeLimits {
            epoch_ms: Some(5),
            fuel: Some(100),
            ..RuntimeLimits::default()
        };
        assert!(RuntimeEngine::new(limits).is_err());
    }
}
