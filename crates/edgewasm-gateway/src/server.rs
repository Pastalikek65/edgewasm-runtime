//! The async HTTP event gateway: config, state assembly, and the accept loop.
//!
//! Built directly on `tokio` + `hyper` (per blueprint). One accept loop fans
//! connections out to per-connection tasks; a background task runs the
//! registry hot-reload scan on a configurable interval; `SIGINT`/`SIGTERM`
//! trigger a graceful shutdown of the accept loop.

use crate::auth::AuthConfig;
use crate::handlers::{GatewayState, dispatch};
use crate::metrics::GatewayMetrics;
use crate::registry::FunctionRegistry;
use crate::util::internal;
use edgewasm_runtime::{
    AotCache, FunctionLoader, LruModuleCache, Result, RuntimeEngine, RuntimeLimits, RuntimeMetrics,
    Sandbox,
};
use hyper_util::rt::{TokioExecutor, TokioIo};
use prometheus::Registry;
use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;

/// Gateway tuning knobs. Populate from CLI flags / config file.
#[derive(Debug, Clone)]
pub struct GatewayConfig {
    /// Bind address (host:port).
    pub listen_addr: SocketAddr,
    /// Directory scanned for `*.wasm` functions.
    pub modules_dir: PathBuf,
    /// On-disk AOT artifact cache directory; `None` disables the disk tier.
    pub aot_dir: Option<PathBuf>,
    /// Per-invocation sandbox limits.
    pub limits: RuntimeLimits,
    /// In-memory LRU byte budget (source bytecode; native code is larger).
    pub lru_max_bytes: usize,
    /// In-memory LRU entry cap.
    pub lru_max_entries: usize,
    /// Upper bound on concurrent in-flight invocations.
    pub max_concurrent: usize,
    /// Upper bound on the accepted request body.
    pub max_body_bytes: usize,
    /// Hot-reload scan interval.
    pub refresh_interval: Duration,
    /// API-key authentication + per-key rate limiting. An empty key set
    /// (the default) disables authentication: open dev mode, with a
    /// startup warning.
    pub auth: AuthConfig,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            listen_addr: "0.0.0.0:8080".parse().expect("static address"),
            modules_dir: PathBuf::from("wasm-modules"),
            aot_dir: Some(PathBuf::from("wasm-modules/.aot")),
            limits: RuntimeLimits::default(),
            lru_max_bytes: 64 * 1024 * 1024,
            lru_max_entries: 256,
            max_concurrent: 64,
            max_body_bytes: 4 * 1024 * 1024,
            refresh_interval: Duration::from_secs(5),
            auth: AuthConfig::default(),
        }
    }
}

/// Run the gateway, shutting down on `SIGINT`/`SIGTERM`.
///
/// # Errors
///
/// Returns [`Error::Internal`] on bind failure, engine/registry construction
/// failure, or invalid limits.
pub async fn serve(cfg: GatewayConfig) -> Result<()> {
    serve_with_shutdown(cfg, shutdown_signal()).await
}

/// Run the gateway, shutting down when `shutdown` resolves (tests inject
/// their own signal here).
///
/// # Errors
///
/// See [`serve`].
pub async fn serve_with_shutdown<F>(cfg: GatewayConfig, shutdown: F) -> Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind(cfg.listen_addr).await.map_err(internal)?;
    serve_listener(cfg, listener, shutdown).await
}

/// Run the gateway on an already-bound listener (used by tests to pick an
/// ephemeral port).
///
/// # Errors
///
/// See [`serve`].
pub async fn serve_listener<F>(cfg: GatewayConfig, listener: TcpListener, shutdown: F) -> Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    cfg.limits.validate()?;
    let local_addr = listener.local_addr().map_err(internal)?;
    let state = build_state(&cfg)?;

    // Background hot-reload scanner.
    let refresh_state = Arc::clone(&state);
    let refresh_interval = cfg.refresh_interval;
    let refresh_task = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(refresh_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            if let Err(e) = refresh_state.registry.refresh() {
                tracing::warn!(error = %e, "registry refresh failed");
            }
        }
    });

    if state.auth.disabled() {
        tracing::warn!(
            "authentication DISABLED (open dev mode) — set EDGEWASM_API_KEYS in production"
        );
    }

    tracing::info!(
        addr = %local_addr,
        modules = %cfg.modules_dir.display(),
        functions = state.registry.list().len(),
        auth = !state.auth.disabled(),
        "edgewasm gateway listening"
    );

    let mut shutdown = Box::pin(shutdown);
    loop {
        tokio::select! {
            () = &mut shutdown => break,
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(accepted) => accepted,
                    Err(e) => {
                        tracing::warn!(error = %e, "accept failed");
                        continue;
                    }
                };
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let service = hyper::service::service_fn(move |req| {
                        let state = Arc::clone(&state);
                        async move { Ok::<_, std::convert::Infallible>(dispatch(req, state).await) }
                    });
                    if let Err(e) = hyper_util::server::conn::auto::Builder::new(
                        TokioExecutor::new(),
                    )
                    .serve_connection_with_upgrades(io, service)
                    .await
                    {
                        tracing::debug!(peer = %peer, error = %e, "connection error");
                    }
                });
            }
        }
    }

    refresh_task.abort();
    tracing::info!("edgewasm gateway shutting down");
    Ok(())
}

/// Assemble the shared gateway state (engine, metrics, registry, sandbox).
fn build_state(cfg: &GatewayConfig) -> Result<Arc<GatewayState>> {
    let engine = Arc::new(RuntimeEngine::new(cfg.limits.clone())?);
    let prom_registry = Registry::new();
    let runtime_metrics = RuntimeMetrics::register(prom_registry.clone()).map_err(internal)?;
    let gateway_metrics = GatewayMetrics::register(prom_registry).map_err(internal)?;
    let sandbox = Sandbox::new(Arc::clone(&engine), Arc::clone(&runtime_metrics));

    let lru = LruModuleCache::new(cfg.lru_max_bytes, cfg.lru_max_entries);
    let aot = match &cfg.aot_dir {
        Some(dir) => Some(AotCache::new(dir)?),
        None => None,
    };
    let loader = FunctionLoader::new(engine, lru, aot);
    let registry = FunctionRegistry::new(cfg.modules_dir.clone(), loader);
    registry.scan()?;

    Ok(Arc::new(GatewayState::new(
        registry,
        sandbox,
        gateway_metrics,
        cfg.max_body_bytes,
        cfg.max_concurrent,
        cfg.auth.clone(),
    )))
}

/// Wait for `SIGINT` (Ctrl-C) or `SIGTERM` and resolve.
async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl-C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}
