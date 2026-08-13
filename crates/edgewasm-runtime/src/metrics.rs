//! Runtime-side Prometheus instrumentation.
//!
//! Metrics are owned here and registered into a [`Registry`] that the gateway
//! exposes at `/metrics` (STEP 4). All metric names follow the blueprint
//! (`docs/ARCHITECTURE.md` §Observability).

use prometheus::{
    HistogramOpts, HistogramVec, IntCounterVec, IntGauge, IntGaugeVec, Opts, Registry,
};
use std::sync::Arc;

/// Default cold-start histogram buckets (nanoseconds): 0.1 ms → 50 ms.
const COLD_START_BUCKETS: &[f64] = &[
    100_000.0,
    250_000.0,
    500_000.0,
    1_000_000.0,
    2_000_000.0,
    5_000_000.0,
    10_000_000.0,
    25_000_000.0,
    50_000_000.0,
];

/// Default execution-duration histogram buckets (milliseconds): 1 → 1 000 ms.
const EXECUTION_BUCKETS: &[f64] = &[1.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1_000.0];

/// All runtime metrics, registered into a [`Registry`] once.
#[derive(Clone)]
pub struct RuntimeMetrics {
    /// Invocations by function and HTTP status.
    pub invocations: IntCounterVec,
    /// Sandbox instantiation cost when the module was cold. (Compilation
    /// happens in the loader before the sandbox, so the true first-invoke
    /// cold start is compile + this value; see `docs/BENCHMARKS.md`.)
    pub cold_start: HistogramVec,
    /// Sandboxed execution duration.
    pub execution: HistogramVec,
    /// In-flight sandboxed invocations (RAII-guarded).
    pub active_sandboxes: IntGauge,
    /// Peak observed linear memory per invocation, by function.
    pub memory_usage: IntGaugeVec,
    registry: Registry,
}

impl RuntimeMetrics {
    /// Create the metric set and register it into `registry`.
    ///
    /// # Errors
    ///
    /// Returns [`prometheus::Error`] if a metric cannot be created or a
    /// collector collides with an existing registration in `registry`.
    pub fn register(registry: Registry) -> Result<Arc<Self>, prometheus::Error> {
        let invocations = IntCounterVec::new(
            Opts::new(
                "edgewasm_invocations_total",
                "Total number of WASM invocations, by function and HTTP status.",
            ),
            &["function", "status"],
        )?;
        let cold_start = HistogramVec::new(
            HistogramOpts::new(
                "edgewasm_cold_start_duration_ns",
                "Sandbox instantiation cost for cold invocations, in nanoseconds (the true cold start also includes compilation, measured by the bench harness as first-invoke wall time).",
            )
            .buckets(COLD_START_BUCKETS.to_vec()),
            &["function"],
        )?;
        let execution = HistogramVec::new(
            HistogramOpts::new(
                "edgewasm_execution_duration_ms",
                "Sandboxed execution duration, in milliseconds.",
            )
            .buckets(EXECUTION_BUCKETS.to_vec()),
            &["function"],
        )?;
        let active_sandboxes = IntGauge::new(
            "edgewasm_active_sandboxes",
            "Number of WASM invocations currently executing.",
        )?;
        let memory_usage = IntGaugeVec::new(
            Opts::new(
                "edgewasm_memory_usage_bytes",
                "Peak linear memory of the most recent invocation per function, in bytes.",
            ),
            &["function"],
        )?;

        let collectors: [Box<dyn prometheus::core::Collector>; 5] = [
            Box::new(invocations.clone()),
            Box::new(cold_start.clone()),
            Box::new(execution.clone()),
            Box::new(active_sandboxes.clone()),
            Box::new(memory_usage.clone()),
        ];
        for collector in collectors {
            registry.register(collector)?;
        }

        Ok(Arc::new(Self {
            invocations,
            cold_start,
            execution,
            active_sandboxes,
            memory_usage,
            registry,
        }))
    }

    /// The registry the metrics were registered into.
    #[must_use]
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// Record one completed invocation.
    #[allow(clippy::cast_precision_loss)] // histogram buckets tolerate f64 rounding
    pub fn record_invocation(
        &self,
        function: &str,
        status: u16,
        cold_start_ns: Option<u64>,
        execution_ms: f64,
        memory_bytes: usize,
    ) {
        self.invocations
            .with_label_values(&[function, &status.to_string()])
            .inc();
        self.execution
            .with_label_values(&[function])
            .observe(execution_ms);
        self.memory_usage
            .with_label_values(&[function])
            .set(i64::try_from(memory_bytes).unwrap_or(i64::MAX));
        if let Some(ns) = cold_start_ns {
            self.cold_start
                .with_label_values(&[function])
                .observe(ns as f64);
        }
    }

    /// Increment the active-sandboxes gauge for the lifetime of the guard.
    #[must_use]
    pub fn active_sandbox_guard(&self) -> ActiveSandboxGuard<'_> {
        self.active_sandboxes.inc();
        ActiveSandboxGuard(&self.active_sandboxes)
    }
}

/// RAII guard that decrements [`RuntimeMetrics::active_sandboxes`] on drop.
pub struct ActiveSandboxGuard<'a>(&'a IntGauge);

impl Drop for ActiveSandboxGuard<'_> {
    fn drop(&mut self) {
        self.0.dec();
    }
}
