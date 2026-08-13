//! Per-sandbox resource limiting.
//!
//! Wraps wasmtime's [`StoreLimits`] and additionally records *which* limit
//! fired, so the sandbox can map failures to the canonical error taxonomy
//! deterministically instead of pattern-matching on error strings.
//!
//! Note on the wasmtime 47 [`ResourceLimiter`] trait shape: `memory_growing`
//! and `table_growing` return `Result<bool>` (`Err` behaves like a trap —
//! used by `trap_on_grow_failure`), while `instances`/`tables`/`memories`
//! return maximum *counts*.

use crate::config::RuntimeLimits;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use wasmtime::{ResourceLimiter, StoreLimits, StoreLimitsBuilder};

/// Which resource limit refused an allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum LimitKind {
    /// No limit fired.
    None = 0,
    /// Linear memory growth refused.
    Memory = 1,
    /// Table growth refused.
    Table = 2,
}

/// A [`ResourceLimiter`] that enforces [`RuntimeLimits`] caps and records the
/// first limit that fired for error classification.
#[derive(Clone)]
pub struct SandboxLimiter {
    limits: StoreLimits,
    max_memory_bytes: usize,
    kind: Arc<AtomicU8>,
}

impl SandboxLimiter {
    /// Build a limiter from the shared runtime limits.
    #[must_use]
    pub fn from_limits(limits: &RuntimeLimits) -> Self {
        let inner = StoreLimitsBuilder::new()
            .memory_size(limits.max_memory_bytes)
            .table_elements(limits.max_table_elements)
            .instances(limits.max_instances)
            .tables(limits.max_tables)
            .memories(limits.max_memories)
            .trap_on_grow_failure(limits.trap_on_grow_failure)
            .build();
        Self {
            limits: inner,
            max_memory_bytes: limits.max_memory_bytes,
            kind: Arc::new(AtomicU8::new(LimitKind::None as u8)),
        }
    }

    /// The first limit that refused an allocation (or [`LimitKind::None`]).
    #[must_use]
    pub fn failed_kind(&self) -> LimitKind {
        match self.kind.load(Ordering::Relaxed) {
            1 => LimitKind::Memory,
            2 => LimitKind::Table,
            _ => LimitKind::None,
        }
    }

    /// The configured linear-memory cap in bytes.
    #[must_use]
    pub fn memory_limit_bytes(&self) -> usize {
        self.max_memory_bytes
    }

    fn record(&self, kind: LimitKind) {
        self.kind.store(kind as u8, Ordering::Relaxed);
    }
}

impl ResourceLimiter for SandboxLimiter {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        match self.limits.memory_growing(current, desired, maximum) {
            Ok(true) => Ok(true),
            Ok(false) => {
                self.record(LimitKind::Memory);
                Ok(false)
            }
            Err(e) => {
                // trap_on_grow_failure surfaces refusals as errors; record the
                // kind so classification stays deterministic.
                self.record(LimitKind::Memory);
                Err(e)
            }
        }
    }

    fn memory_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        self.limits.memory_grow_failed(error)
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        match self.limits.table_growing(current, desired, maximum) {
            Ok(true) => Ok(true),
            Ok(false) => {
                self.record(LimitKind::Table);
                Ok(false)
            }
            Err(e) => {
                self.record(LimitKind::Table);
                Err(e)
            }
        }
    }

    fn table_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        self.limits.table_grow_failed(error)
    }

    fn instances(&self) -> usize {
        self.limits.instances()
    }

    fn tables(&self) -> usize {
        self.limits.tables()
    }

    fn memories(&self) -> usize {
        self.limits.memories()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limiter_defaults_match_runtime_limits() {
        let limits = crate::config::RuntimeLimits::default();
        let limiter = SandboxLimiter::from_limits(&limits);
        assert_eq!(limiter.memory_limit_bytes(), limits.max_memory_bytes);
        assert_eq!(limiter.failed_kind(), LimitKind::None);
    }
}
