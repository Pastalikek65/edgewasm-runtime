//! Benchmark harness for EdgeWasm-Runtime.
//!
//! Spins up the gateway **in-process** on an ephemeral port, scans the given
//! modules directory, and measures:
//!
//! * **hot-path latency** — p50/p95/p99 wall-clock per function over
//!   `--requests` invocations at `--concurrency` in-flight;
//! * **cold-start tail** — uploading a fresh module and timing its first
//!   invocation (compile + instantiate + execute), plus the pure
//!   compile/instantiate cost read back from the
//!   `edgewasm_cold_start_duration_ns` histogram;
//! * **footprint** — process RSS (`VmRSS`) from `/proc/self/status`.
//!
//! Usage: `cargo run --release -p edgewasm-cli --example bench -- --modules-dir wasm-modules`

use clap::Parser;
use edgewasm_gateway::{GatewayConfig, serve_listener};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

/// Sample request body sent to every function (echo ignores it, the JSON
/// processor computes statistics over `values[]`).
const SAMPLE_BODY: &[u8] = br#"{"hello":"bench","values":[1,2,3,4,5]}"#;

#[derive(Debug, Parser)]
#[command(name = "bench", about = "EdgeWasm-Runtime benchmark harness")]
struct BenchArgs {
    /// Directory containing `*.wasm` functions
    #[arg(long, default_value = "wasm-modules")]
    modules_dir: PathBuf,

    /// Requests per benchmarked function
    #[arg(long, default_value_t = 1_000)]
    requests: usize,

    /// Concurrent in-flight requests
    #[arg(long, default_value_t = 16)]
    concurrency: usize,

    /// Warm-up requests per function
    #[arg(long, default_value_t = 100)]
    warmup: usize,
}

#[allow(clippy::too_many_lines)] // linear orchestration; readability over splitting
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = BenchArgs::parse();
    anyhow::ensure!(
        args.requests > 0 && args.warmup > 0 && args.concurrency > 0,
        "requests, warmup and concurrency must be positive"
    );

    // ---- spin up the gateway in-process -----------------------------------
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (tx, rx) = oneshot::channel::<()>();
    let cfg = GatewayConfig {
        listen_addr: addr,
        modules_dir: args.modules_dir.clone(),
        aot_dir: Some(args.modules_dir.join(".aot")),
        ..GatewayConfig::default()
    };
    let shutdown = async move {
        let _ = rx.await;
    };
    let server = tokio::spawn(async move {
        serve_listener(cfg, listener, shutdown)
            .await
            .expect("gateway runs");
    });
    let client = reqwest::Client::new();
    wait_ready(&client, addr).await;
    let base = format!("http://{addr}");

    // ---- discover functions ------------------------------------------------
    let functions: Vec<String> = client
        .get(format!("{base}/api/v1/functions"))
        .send()
        .await?
        .json::<serde_json::Value>()
        .await?
        .get("functions")
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                // synthetic cold-start probes from crashed runs are never
                // benchmarked — the harness deletes them when it finishes
                .filter(|id| !id.starts_with("bench-cold-"))
                .collect()
        })
        .unwrap_or_default();

    println!("EdgeWasm-Runtime benchmark");
    println!("  modules dir : {}", args.modules_dir.display());
    println!(
        "  functions   : {}",
        if functions.is_empty() {
            "(none)".to_owned()
        } else {
            functions.join(", ")
        }
    );
    println!(
        "  requests    : {} (concurrency {}, warm-up {})",
        args.requests, args.concurrency, args.warmup
    );
    println!(
        "  {:<16} {:>10} {:>9} {:>9} {:>9}",
        "function", "requests", "p50", "p95", "p99"
    );

    // ---- hot-path latency per function ------------------------------------
    for id in &functions {
        let url = format!("{base}/api/v1/functions/{id}");

        // warm-up (also filters out non-2xx functions such as the
        // infinite-loop / memory-bomb proofs). Sandbox outcomes are
        // deterministic, so a single failure means "skip" — no point
        // burning the rest of the warm-up on 500 ms timeouts.
        let mut warmup_ok = 0;
        for _ in 0..args.warmup {
            if invoke_ok(&client, &url).await {
                warmup_ok += 1;
            } else {
                break;
            }
        }
        if warmup_ok == 0 {
            println!("  {id:<16} {:>10}", "(skipped: never 2xx)");
            continue;
        }

        let mut latencies = Vec::with_capacity(args.requests);
        let mut ok = 0usize;
        let mut in_flight = 0usize;
        let mut sent = 0usize;
        let mut tasks = tokio::task::JoinSet::new();
        while sent < args.requests || !tasks.is_empty() {
            while in_flight < args.concurrency && sent < args.requests {
                let client = client.clone();
                let url = url.clone();
                tasks.spawn(async move {
                    let t0 = Instant::now();
                    let status = client.post(&url).body(SAMPLE_BODY).send().await;
                    (t0.elapsed(), status)
                });
                in_flight += 1;
                sent += 1;
            }
            if let Some(result) = tasks.join_next().await {
                in_flight -= 1;
                if let Ok((latency, Ok(resp))) = result {
                    if resp.status().is_success() {
                        latencies.push(latency);
                        ok += 1;
                    }
                }
            }
        }
        latencies.sort_unstable();
        println!(
            "  {id:<16} {ok:>10} {:>8.2}ms {:>8.2}ms {:>8.2}ms",
            percentile(&latencies, 50).as_secs_f64() * 1_000.0,
            percentile(&latencies, 95).as_secs_f64() * 1_000.0,
            percentile(&latencies, 99).as_secs_f64() * 1_000.0,
        );
    }

    // ---- cold-start tail ---------------------------------------------------
    let echo_path = args.modules_dir.join("echo.wasm");
    if let Ok(echo_bytes) = std::fs::read(&echo_path) {
        let cold_id = format!("bench-cold-{}", std::process::id());
        let put = client
            .put(format!("{base}/api/v1/functions/{cold_id}"))
            .body(echo_bytes)
            .send()
            .await?;
        anyhow::ensure!(put.status().is_success(), "cold-start upload failed");

        let t0 = Instant::now();
        let resp = client
            .post(format!("{base}/api/v1/functions/{cold_id}"))
            .body(SAMPLE_BODY)
            .send()
            .await?;
        let wall_ms = t0.elapsed().as_secs_f64() * 1_000.0;
        anyhow::ensure!(resp.status().is_success(), "cold-start invoke failed");

        // pure compile+instantiate cost from the cold-start histogram
        let metrics = client
            .get(format!("{base}/metrics"))
            .send()
            .await?
            .text()
            .await?;
        let sum = scrape_metric(&metrics, "edgewasm_cold_start_duration_ns_sum", &cold_id);
        let count = scrape_metric(&metrics, "edgewasm_cold_start_duration_ns_count", &cold_id);

        println!("  --------------------------------------------------------");
        println!("  cold start (first invoke, wall clock) : {wall_ms:.2} ms");
        if count > 0.0 {
            println!(
                "  cold start (compile+instantiate, avg)  : {:.2} ms",
                sum / count / 1_000_000.0
            );
        }

        // unload the probe: deletes the source module, the in-memory cache
        // entry, and the on-disk AOT artifact, so runs never leak
        // `bench-cold-*` files into the modules directory
        let del = client
            .delete(format!("{base}/api/v1/functions/{cold_id}"))
            .send()
            .await?;
        anyhow::ensure!(del.status().is_success(), "cold-start cleanup failed");
    } else {
        println!("  --------------------------------------------------------");
        println!("  cold start: skipped (no echo.wasm in modules dir)");
    }

    // ---- footprint ---------------------------------------------------------
    println!("  RSS (VmRSS)                             : {}", rss_mib());

    let _ = tx.send(());
    let _ = server.await;
    Ok(())
}

/// Poll `/healthz` until the gateway answers.
async fn wait_ready(client: &reqwest::Client, addr: std::net::SocketAddr) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let ok = client
            .get(format!("http://{addr}/healthz"))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if ok {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "gateway did not become ready"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// One invocation; `true` when the gateway answered 2xx.
async fn invoke_ok(client: &reqwest::Client, url: &str) -> bool {
    client
        .post(url)
        .body(SAMPLE_BODY)
        .send()
        .await
        .is_ok_and(|r| r.status().is_success())
}

/// Nearest-rank percentile over a sorted latency slice (`pct` in 0..=100).
fn percentile(sorted: &[Duration], pct: u64) -> Duration {
    if sorted.is_empty() {
        return Duration::ZERO;
    }
    let index = (sorted.len() as u64).saturating_mul(pct) / 100;
    let index = index.min(sorted.len() as u64 - 1) as usize;
    sorted[index]
}

/// Parse a scalar Prometheus sample for a given label value:
/// `edgewasm_cold_start_duration_ns_sum{function="bench-cold-1"} 123`.
fn scrape_metric(metrics: &str, name: &str, label: &str) -> f64 {
    metrics
        .lines()
        .find(|line| line.starts_with(name) && line.contains(&format!("function=\"{label}\"")))
        .and_then(|line| line.rsplit(' ').next())
        .and_then(|value| value.trim().parse::<f64>().ok())
        .unwrap_or(0.0)
}

/// Resident set size in MiB, from `/proc/self/status` (Linux).
fn rss_mib() -> String {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let rss_kib = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|value| value.trim().trim_end_matches(" kB").parse::<f64>().ok())
        .unwrap_or(0.0);
    format!("{:.1} MiB", rss_kib / 1024.0)
}
