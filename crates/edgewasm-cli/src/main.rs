//! `edgewasmd` — the EdgeWasm-Runtime daemon binary.
//!
//! ```text
//! edgewasmd serve   --listen 0.0.0.0:8080 --modules-dir wasm-modules
//! edgewasmd compile --module foo.wasm --out foo.ewrpc
//! edgewasmd list    --modules-dir wasm-modules
//! ```

mod cli;
mod compile;
mod list;
mod serve;

use clap::Parser;
use cli::{Cli, Command};

/// Initialise structured tracing; the serve subcommand selects `text`/`json`.
fn init_tracing(log_format: &str) {
    use tracing_subscriber::EnvFilter;

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt().with_env_filter(filter);
    match log_format {
        "json" => builder.json().init(),
        _ => builder.init(),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    let log_format = match &cli.command {
        Command::Serve(args) => args.log_format.clone(),
        Command::Compile(_) | Command::List(_) => "text".to_owned(),
    };
    init_tracing(&log_format);

    match cli.command {
        Command::Serve(args) => serve::run(args).await,
        Command::Compile(args) => compile::run(args),
        Command::List(args) => list::run(&args),
    }
}
