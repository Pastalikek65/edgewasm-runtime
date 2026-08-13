//! `edgewasmd serve` — assemble the gateway configuration and run it.

use crate::cli::{DEFAULT_LRU_BYTES, DEFAULT_LRU_ENTRIES, ServeArgs};
use edgewasm_gateway::{AuthConfig, GatewayConfig, RateLimitBackend};
use edgewasm_runtime::config::RuntimeLimits;
use std::time::Duration;

/// Run the gateway until `SIGINT`/`SIGTERM`.
///
/// # Errors
///
/// Returns on invalid limits or gateway startup failure (bind, engine,
/// registry scan).
pub(crate) async fn run(args: ServeArgs) -> anyhow::Result<()> {
    let limits = RuntimeLimits {
        max_memory_bytes: args.max_memory_bytes,
        timeout_ms: args.timeout_ms,
        ..RuntimeLimits::default()
    };
    limits.validate()?;

    // `value_parser` in the CLI restricts this to "local" | "redis", so the
    // FromStr below cannot fail for CLI users (it can for library callers).
    let backend: RateLimitBackend = args
        .rate_limit_backend
        .parse()
        .map_err(|e: String| anyhow::anyhow!(e))?;
    let auth = AuthConfig::parse_backend(
        args.api_keys.as_deref().unwrap_or(""),
        args.rate_limit_rps,
        backend,
        &args.redis_url,
    )
    .await?;

    let cfg = GatewayConfig {
        listen_addr: args.listen,
        modules_dir: args.modules_dir.clone(),
        aot_dir: args.aot_dir.or_else(|| Some(args.modules_dir.join(".aot"))),
        limits,
        lru_max_bytes: DEFAULT_LRU_BYTES,
        lru_max_entries: DEFAULT_LRU_ENTRIES,
        max_concurrent: args.max_concurrent,
        max_body_bytes: args.max_body_bytes,
        refresh_interval: Duration::from_millis(args.refresh_ms),
        auth,
    };

    edgewasm_gateway::serve(cfg)
        .await
        .map_err(anyhow::Error::from)
}
