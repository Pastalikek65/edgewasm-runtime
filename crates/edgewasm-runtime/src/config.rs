//! Sandbox limits and execution-budget configuration.
//!
//! Every invocation is governed by one [`RuntimeLimits`] instance shared
//! through an [`Arc`](std::sync::Arc). The struct is (de)serializable so the
//! CLI can populate it from flags or a TOML file (STEP 4).

use crate::error::Result;
use edgewasm_core::error::Error;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Default hard cap on total linear memory per sandbox (64 MiB).
pub const DEFAULT_MAX_MEMORY_BYTES: usize = 64 * 1024 * 1024;
/// Default wall-clock execution budget per invocation (500 ms).
pub const DEFAULT_TIMEOUT_MS: u64 = 500;
/// Default epoch watchdog tick interval (10 ms → 50 checks within 500 ms).
pub const DEFAULT_EPOCH_MS: u64 = 10;
/// Default cap on captured stdout/stderr per invocation (1 MiB).
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 1024 * 1024;
/// Default cap on table elements per sandbox.
pub const DEFAULT_MAX_TABLE_ELEMENTS: usize = 10_000;
/// Default cap on instances per sandbox store.
pub const DEFAULT_MAX_INSTANCES: usize = 1_000;
/// Default cap on tables per sandbox store.
pub const DEFAULT_MAX_TABLES: usize = 1_000;
/// Default cap on linear memories per sandbox store.
pub const DEFAULT_MAX_MEMORIES: usize = 1;
/// Default maximum wasm stack size.
pub const DEFAULT_MAX_WASM_STACK: usize = 512 * 1024;

/// How the runtime enforces a deterministic execution budget.
///
/// **Exactly one mechanism is active per engine** — Wasmtime does not allow
/// fuel and epoch interruption on the same store, so [`RuntimeLimits`]
/// validates mutual exclusivity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionBudget {
    /// Cooperative wall-clock interruption: a background thread bumps the
    /// engine epoch every `interval_ms`; the sandbox sets a deadline that
    /// fires at approximately `timeout_ms`. The primary kill switch.
    Epoch {
        /// Background ticker cadence in milliseconds; the sandbox derives
        /// its deadline from `timeout_ms / interval_ms`.
        interval_ms: u64,
    },
    /// Deterministic instruction-count budget: the store is granted `units`
    /// of fuel; exhaustion traps as `OutOfFuel`.
    Fuel {
        /// Instruction-count budget granted per invocation.
        units: u64,
    },
    /// No built-in metering (not recommended — see docs/ARCHITECTURE.md §7).
    Disabled,
}

/// Resource and execution limits applied to every sandboxed invocation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeLimits {
    /// Hard cap on total linear memory per sandbox, in bytes.
    pub max_memory_bytes: usize,
    /// Wall-clock execution budget per invocation, in milliseconds.
    pub timeout_ms: u64,
    /// Epoch watchdog tick interval in milliseconds. `None` disables epochs.
    pub epoch_ms: Option<u64>,
    /// Fuel budget per invocation. `None` disables fuel metering.
    pub fuel: Option<u64>,
    /// Cap on captured stdout/stderr bytes per invocation.
    pub max_output_bytes: usize,
    /// Max table elements per sandbox.
    pub max_table_elements: usize,
    /// Max instances per sandbox store.
    pub max_instances: usize,
    /// Max tables per sandbox store.
    pub max_tables: usize,
    /// Max linear memories per sandbox store.
    pub max_memories: usize,
    /// Max wasm stack size in bytes.
    pub max_wasm_stack: usize,
    /// When true, a refused `memory.grow` traps instead of returning `-1`,
    /// making the sandbox fail fast and deterministic on memory bombs.
    pub trap_on_grow_failure: bool,
}

impl Default for RuntimeLimits {
    fn default() -> Self {
        Self {
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            epoch_ms: Some(DEFAULT_EPOCH_MS),
            fuel: None,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            max_table_elements: DEFAULT_MAX_TABLE_ELEMENTS,
            max_instances: DEFAULT_MAX_INSTANCES,
            max_tables: DEFAULT_MAX_TABLES,
            max_memories: DEFAULT_MAX_MEMORIES,
            max_wasm_stack: DEFAULT_MAX_WASM_STACK,
            trap_on_grow_failure: true,
        }
    }
}

impl RuntimeLimits {
    /// Wall-clock budget as a [`Duration`].
    #[must_use]
    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms)
    }

    /// The selected execution budget, or an error if both mechanisms are set.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Internal`] when both `epoch_ms` and `fuel` are
    /// configured (they are mutually exclusive in wasmtime).
    pub fn execution_budget(&self) -> Result<ExecutionBudget> {
        match (self.epoch_ms, self.fuel) {
            (Some(_), Some(_)) => Err(Error::Internal(anyhow::anyhow!(
                "epoch interruption and fuel metering are mutually exclusive; set exactly one"
            ))),
            (Some(interval_ms), None) => Ok(ExecutionBudget::Epoch { interval_ms }),
            (None, Some(units)) => Ok(ExecutionBudget::Fuel { units }),
            (None, None) => Ok(ExecutionBudget::Disabled),
        }
    }

    /// Validate invariants; returns the first problem found.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Internal`] on a zero limit, a zero timeout, a zero
    /// epoch interval, or conflicting epoch+fuel configuration.
    pub fn validate(&self) -> Result<()> {
        if self.max_memory_bytes == 0 {
            return Err(Error::Internal(anyhow::anyhow!(
                "max_memory_bytes must be non-zero"
            )));
        }
        if self.timeout_ms == 0 {
            return Err(Error::Internal(anyhow::anyhow!(
                "timeout_ms must be non-zero"
            )));
        }
        if let Some(ms) = self.epoch_ms {
            if ms == 0 {
                return Err(Error::Internal(anyhow::anyhow!(
                    "epoch_ms must be non-zero"
                )));
            }
        }
        self.execution_budget().map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_limits_are_valid() {
        let limits = RuntimeLimits::default();
        assert!(limits.validate().is_ok());
        assert_eq!(
            limits.execution_budget().unwrap(),
            ExecutionBudget::Epoch {
                interval_ms: DEFAULT_EPOCH_MS
            }
        );
    }

    #[test]
    fn epoch_and_fuel_are_mutually_exclusive() {
        let limits = RuntimeLimits {
            epoch_ms: Some(10),
            fuel: Some(1_000),
            ..RuntimeLimits::default()
        };
        assert!(limits.validate().is_err());
    }

    #[test]
    fn timeout_is_converted_to_duration() {
        let limits = RuntimeLimits {
            timeout_ms: 250,
            ..RuntimeLimits::default()
        };
        assert_eq!(limits.timeout(), Duration::from_millis(250));
    }
}
