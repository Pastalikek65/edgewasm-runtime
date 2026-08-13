//! Gateway-side Prometheus instrumentation.
//!
//! Registered alongside the runtime metrics into the **same** [`Registry`]
//! that the `/metrics` handler exposes, so one scrape carries the full
//! platform picture (see `docs/ARCHITECTURE.md` §Observability).

use prometheus::{IntCounter, IntCounterVec, Opts, Registry};
use std::sync::Arc;

/// HTTP + cache metrics owned by the gateway.
#[derive(Clone)]
pub struct GatewayMetrics {
    /// Requests by route and HTTP status (`edgewasm_http_requests_total`).
    pub http_requests: IntCounterVec,
    /// Invocations served from the in-memory LRU (`edgewasm_cache_hits_total`).
    pub cache_hits: IntCounter,
    /// Invocations that compiled or deserialized (`edgewasm_cache_misses_total`).
    pub cache_misses: IntCounter,
    /// Requests rejected by the per-key rate limiter (`edgewasm_rate_limited_total`).
    pub rate_limited: IntCounter,
    registry: Registry,
}

impl GatewayMetrics {
    /// Create the metric set and register it into `registry`.
    ///
    /// # Errors
    ///
    /// Returns [`prometheus::Error`] if a metric cannot be created or a
    /// collector collides with an existing registration in `registry`.
    pub fn register(registry: Registry) -> Result<Arc<Self>, prometheus::Error> {
        let http_requests = IntCounterVec::new(
            Opts::new(
                "edgewasm_http_requests_total",
                "HTTP requests handled by the gateway, by route and status.",
            ),
            &["route", "status"],
        )?;
        let cache_hits = IntCounter::new(
            "edgewasm_cache_hits_total",
            "Invocations served from the in-memory compiled-module cache.",
        )?;
        let cache_misses = IntCounter::new(
            "edgewasm_cache_misses_total",
            "Invocations that required compilation or AOT artifact deserialization.",
        )?;
        let rate_limited = IntCounter::new(
            "edgewasm_rate_limited_total",
            "Requests rejected by the per-key rate limiter.",
        )?;

        let collectors: [Box<dyn prometheus::core::Collector>; 4] = [
            Box::new(http_requests.clone()),
            Box::new(cache_hits.clone()),
            Box::new(cache_misses.clone()),
            Box::new(rate_limited.clone()),
        ];
        for collector in collectors {
            registry.register(collector)?;
        }

        Ok(Arc::new(Self {
            http_requests,
            cache_hits,
            cache_misses,
            rate_limited,
            registry,
        }))
    }

    /// The registry all metrics (runtime + gateway) were registered into.
    #[must_use]
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// Record one handled request.
    pub fn record_request(&self, route: &str, status: u16) {
        self.http_requests
            .with_label_values(&[route, &status.to_string()])
            .inc();
    }
}
