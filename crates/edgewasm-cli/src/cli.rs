//! `edgewasmd` command-line surface (clap derive).
//!
//! Every option supports an `EDGEWASM_*` environment variable fallback so
//! the daemon can be configured by orchestrators without CLI surgery.

use clap::{Args, Parser, Subcommand};
use edgewasm_runtime::config::{DEFAULT_MAX_MEMORY_BYTES, DEFAULT_TIMEOUT_MS};
use std::net::SocketAddr;
use std::path::PathBuf;

/// Default LRU byte budget (source bytecode; native code is larger).
pub(crate) const DEFAULT_LRU_BYTES: usize = 64 * 1024 * 1024;
/// Default LRU entry cap.
pub(crate) const DEFAULT_LRU_ENTRIES: usize = 256;
/// Default max concurrent in-flight invocations.
pub(crate) const DEFAULT_MAX_CONCURRENT: usize = 64;
/// Default max accepted request body (4 MiB).
pub(crate) const DEFAULT_MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Default hot-reload scan interval in milliseconds.
pub(crate) const DEFAULT_REFRESH_MS: u64 = 5_000;

/// EdgeWasm-Runtime — ultra-fast WebAssembly serverless execution platform.
#[derive(Debug, Parser)]
#[command(name = "edgewasmd", version, about, long_about = None)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Command,
}

/// Subcommands of `edgewasmd`.
#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Run the HTTP gateway
    Serve(ServeArgs),
    /// AOT-precompile a wasm module into a native artifact
    Compile(CompileArgs),
    /// List functions discovered in a modules directory
    List(ListArgs),
}

/// `edgewasmd serve` — run the HTTP gateway.
#[derive(Debug, Args)]
pub(crate) struct ServeArgs {
    /// Address to bind (host:port)
    #[arg(long, env = "EDGEWASM_LISTEN", default_value = "0.0.0.0:8080")]
    pub(crate) listen: SocketAddr,

    /// Directory containing `*.wasm` functions
    #[arg(long, env = "EDGEWASM_MODULES_DIR", default_value = "wasm-modules")]
    pub(crate) modules_dir: PathBuf,

    /// On-disk AOT artifact cache directory (default: `<modules-dir>/.aot`)
    #[arg(long, env = "EDGEWASM_AOT_DIR")]
    pub(crate) aot_dir: Option<PathBuf>,

    /// Per-invocation memory cap, in bytes
    #[arg(
        long,
        env = "EDGEWASM_MAX_MEMORY_BYTES",
        default_value_t = DEFAULT_MAX_MEMORY_BYTES
    )]
    pub(crate) max_memory_bytes: usize,

    /// Per-invocation execution budget, in milliseconds
    #[arg(long, env = "EDGEWASM_TIMEOUT_MS", default_value_t = DEFAULT_TIMEOUT_MS)]
    pub(crate) timeout_ms: u64,

    /// Max concurrent in-flight invocations (excess → HTTP 503)
    #[arg(
        long,
        env = "EDGEWASM_MAX_CONCURRENT",
        default_value_t = DEFAULT_MAX_CONCURRENT
    )]
    pub(crate) max_concurrent: usize,

    /// Max accepted request/upload body, in bytes
    #[arg(
        long,
        env = "EDGEWASM_MAX_BODY_BYTES",
        default_value_t = DEFAULT_MAX_BODY_BYTES
    )]
    pub(crate) max_body_bytes: usize,

    /// Hot-reload scan interval, in milliseconds
    #[arg(long, env = "EDGEWASM_REFRESH_MS", default_value_t = DEFAULT_REFRESH_MS)]
    pub(crate) refresh_ms: u64,

    /// Comma-separated API keys; each entry is `key` (role `admin`) or
    /// `key:role` where role is `admin` or `invoke`. Unset = auth disabled
    /// (open dev mode, warned at startup).
    #[arg(long, env = "EDGEWASM_API_KEYS")]
    pub(crate) api_keys: Option<String>,

    /// Per-key fixed-window request rate limit (requests/second; 0 =
    /// disabled). Only meaningful when API keys are configured.
    #[arg(long, env = "EDGEWASM_RATE_LIMIT_RPS", default_value_t = 0)]
    pub(crate) rate_limit_rps: u64,

    /// Rate-limit backend: `local` (in-process) or `redis` (shared across
    /// replicas; requires `--redis-url`).
    #[arg(
        long,
        env = "EDGEWASM_RATE_LIMIT_BACKEND",
        default_value = "local",
        value_parser = ["local", "redis"]
    )]
    pub(crate) rate_limit_backend: String,

    /// Redis connection URL for the `redis` rate-limit backend.
    #[arg(
        long,
        env = "EDGEWASM_REDIS_URL",
        default_value = "redis://127.0.0.1:6379"
    )]
    pub(crate) redis_url: String,

    /// Log format: `text` or `json`
    #[arg(
        long,
        env = "EDGEWASM_LOG_FORMAT",
        default_value = "text",
        value_parser = ["text", "json"]
    )]
    pub(crate) log_format: String,
}

/// `edgewasmd compile` — AOT-precompile a module.
#[derive(Debug, Args)]
pub(crate) struct CompileArgs {
    /// Input `*.wasm` module
    #[arg(long)]
    pub(crate) module: PathBuf,

    /// Output artifact path (default: `<module>.ewrpc`)
    #[arg(long)]
    pub(crate) out: Option<PathBuf>,
}

/// `edgewasmd list` — list discovered functions.
#[derive(Debug, Args)]
pub(crate) struct ListArgs {
    /// Directory containing `*.wasm` functions
    #[arg(long, env = "EDGEWASM_MODULES_DIR", default_value = "wasm-modules")]
    pub(crate) modules_dir: PathBuf,
}
