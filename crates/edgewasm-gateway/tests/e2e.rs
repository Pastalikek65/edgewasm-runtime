//! End-to-end HTTP integration suite for the gateway.
//!
//! Every test spawns a real gateway on an ephemeral port with a fresh temp
//! modules directory, uploads WAT-compiled `wasm32-wasip1` modules over HTTP
//! and exercises the full request lifecycle: invoke (body → stdin, stdout →
//! response), watchdog kills, memory caps, hot-reload, metrics and
//! management endpoints.
//!
//! When `EDGEWASM_MODULES_DIR` is set (see `make test`), an extra test
//! verifies the built example functions are present — the suite itself never
//! depends on them.

use edgewasm_gateway::{GatewayConfig, serve_listener};
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

// ---------------------------------------------------------------------------
// WAT modules (mirrors the runtime sandbox suite)
// ---------------------------------------------------------------------------

/// Writes a fixed string to stdout.
const WAT_ECHO: &str = r#"
(module
  (import "wasi_snapshot_preview1" "fd_write"
    (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 16) "hello from wasm")
  (func (export "_start")
    (i32.store (i32.const 0) (i32.const 16))
    (i32.store (i32.const 4) (i32.const 15))
    (drop (call $fd_write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))
  )
)
"#;

/// Same shape, different payload (hot-reload detection).
const WAT_ECHO_V2: &str = r#"
(module
  (import "wasi_snapshot_preview1" "fd_write"
    (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 16) "hello from wasm v2") ;; 18 bytes
  (func (export "_start")
    (i32.store (i32.const 0) (i32.const 16))
    (i32.store (i32.const 4) (i32.const 18))
    (drop (call $fd_write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))
  )
)
"#;

/// Stdin → stdout bridge.
const WAT_STDIN_ECHO: &str = r#"
(module
  (import "wasi_snapshot_preview1" "fd_read"
    (func $fd_read (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write"
    (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (func (export "_start")
    (i32.store (i32.const 0) (i32.const 64))
    (i32.store (i32.const 4) (i32.const 4096))
    (drop (call $fd_read (i32.const 0) (i32.const 0) (i32.const 1) (i32.const 8)))
    (i32.store (i32.const 16) (i32.const 64))
    (i32.store (i32.const 20) (i32.load (i32.const 8)))
    (drop (call $fd_write (i32.const 1) (i32.const 16) (i32.const 1) (i32.const 24)))
  )
)
"#;

/// Unbounded busy loop — killed by the epoch watchdog.
const WAT_INFINITE_LOOP: &str = r#"
(module
  (func (export "_start")
    (loop $l (br $l)))
)
"#;

/// Grows memory far beyond any sane cap.
const WAT_MEMORY_BOMB: &str = r#"
(module
  (import "wasi_snapshot_preview1" "proc_exit"
    (func $exit (param i32)))
  (memory (export "memory") 1 1000)
  (func (export "_start")
    (drop (memory.grow (i32.const 500)))
    (call $exit (i32.const 0)))
)
"#;

fn wasm_bytes(wat: &str) -> Vec<u8> {
    wat::parse_str(wat).expect("WAT parses")
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct TestGateway {
    addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    _handle: tokio::task::JoinHandle<()>,
    client: reqwest::Client,
}

impl Drop for TestGateway {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

impl TestGateway {
    fn base(&self) -> String {
        format!("http://{}", self.addr)
    }

    async fn invoke(&self, id: &str, body: &[u8]) -> reqwest::Response {
        self.client
            .post(format!("{}/api/v1/functions/{id}", self.base()))
            .body(body.to_vec())
            .send()
            .await
            .expect("invoke request")
    }

    async fn upload(&self, id: &str, bytes: &[u8]) -> reqwest::Response {
        self.client
            .put(format!("{}/api/v1/functions/{id}", self.base()))
            .body(bytes.to_vec())
            .send()
            .await
            .expect("upload request")
    }

    async fn delete(&self, id: &str) -> reqwest::Response {
        self.client
            .delete(format!("{}/api/v1/functions/{id}", self.base()))
            .send()
            .await
            .expect("delete request")
    }

    async fn invoke_as(&self, key: &str, id: &str, body: &[u8]) -> reqwest::Response {
        self.client
            .post(format!("{}/api/v1/functions/{id}", self.base()))
            .header("X-API-Key", key)
            .body(body.to_vec())
            .send()
            .await
            .expect("invoke request")
    }

    async fn upload_as(&self, key: &str, id: &str, bytes: &[u8]) -> reqwest::Response {
        self.client
            .put(format!("{}/api/v1/functions/{id}", self.base()))
            .header("X-API-Key", key)
            .body(bytes.to_vec())
            .send()
            .await
            .expect("upload request")
    }

    async fn list_as(&self, key: &str) -> reqwest::Response {
        self.client
            .get(format!("{}/api/v1/functions", self.base()))
            .header("X-API-Key", key)
            .send()
            .await
            .expect("list request")
    }

    async fn metrics_as(&self, key: &str) -> reqwest::Response {
        self.client
            .get(format!("{}/metrics", self.base()))
            .header("X-API-Key", key)
            .send()
            .await
            .expect("metrics request")
    }
}

/// Spawn a gateway on an ephemeral port over `modules_dir`.
async fn spawn_gateway(modules_dir: &Path, tune: impl FnOnce(&mut GatewayConfig)) -> TestGateway {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("ephemeral bind");
    let addr = listener.local_addr().expect("local addr");
    let (tx, rx) = oneshot::channel::<()>();

    let mut cfg = GatewayConfig {
        listen_addr: addr,
        modules_dir: modules_dir.to_path_buf(),
        aot_dir: Some(modules_dir.join(".aot")),
        refresh_interval: Duration::from_millis(25),
        ..GatewayConfig::default()
    };
    tune(&mut cfg);

    let handle = tokio::spawn(async move {
        let shutdown = async move {
            let _ = rx.await;
        };
        serve_listener(cfg, listener, shutdown)
            .await
            .expect("gateway runs");
    });

    TestGateway {
        addr,
        shutdown: Some(tx),
        _handle: handle,
        client: reqwest::Client::new(),
    }
}

async fn wait_ready(gw: &TestGateway) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let resp = gw.client.get(format!("{}/healthz", gw.base())).send().await;
        if matches!(resp, Ok(r) if r.status().is_success()) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "gateway did not become ready"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// ---------------------------------------------------------------------------
// Invocation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn invoke_echo_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let gw = spawn_gateway(dir.path(), |_| {}).await;
    wait_ready(&gw).await;

    assert_eq!(gw.upload("echo", &wasm_bytes(WAT_ECHO)).await.status(), 200);

    let resp = gw.invoke("echo", b"").await;
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.bytes().await.unwrap().as_ref(), b"hello from wasm");
}

#[tokio::test]
async fn request_body_is_bridged_to_stdin() {
    let dir = tempfile::tempdir().unwrap();
    let gw = spawn_gateway(dir.path(), |_| {}).await;
    wait_ready(&gw).await;

    gw.upload("bridge", &wasm_bytes(WAT_STDIN_ECHO)).await;
    let resp = gw.invoke("bridge", b"ping").await;
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.bytes().await.unwrap().as_ref(), b"ping");
}

#[tokio::test]
async fn concurrent_invocations_all_succeed_and_gauge_returns_to_zero() {
    let dir = tempfile::tempdir().unwrap();
    let gw = spawn_gateway(dir.path(), |_| {}).await;
    wait_ready(&gw).await;

    gw.upload("echo", &wasm_bytes(WAT_STDIN_ECHO)).await;

    let url = format!("{}/api/v1/functions/echo", gw.base());
    let mut set = tokio::task::JoinSet::new();
    for i in 0..50 {
        let client = gw.client.clone();
        let url = url.clone();
        let body = format!("req-{i}");
        set.spawn(async move {
            let resp = client
                .post(&url)
                .body(body.clone())
                .send()
                .await
                .expect("request");
            let status = resp.status();
            let bytes = resp.bytes().await.expect("body").to_vec();
            (status, bytes)
        });
    }

    while let Some(result) = set.join_next().await {
        let (status, bytes) = result.expect("task");
        assert_eq!(status, 200, "concurrent invocation failed");
        let body = String::from_utf8_lossy(&bytes);
        assert!(
            body.starts_with("req-"),
            "echo must return its own body, got {body:?}"
        );
    }

    // gauge hygiene under concurrency: no sandbox leaked
    let text = gw
        .client
        .get(format!("{}/metrics", gw.base()))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        text.contains("edgewasm_active_sandboxes 0"),
        "active-sandbox gauge must return to zero: {text}"
    );
}

#[tokio::test]
async fn second_invocation_is_a_cache_hit() {
    let dir = tempfile::tempdir().unwrap();
    let gw = spawn_gateway(dir.path(), |_| {}).await;
    wait_ready(&gw).await;

    gw.upload("echo", &wasm_bytes(WAT_ECHO)).await;
    assert_eq!(gw.invoke("echo", b"").await.status(), 200);
    assert_eq!(gw.invoke("echo", b"").await.status(), 200);

    let text = gw
        .client
        .get(format!("{}/metrics", gw.base()))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        text.contains("edgewasm_cache_misses_total 1"),
        "first invoke must compile: {text}"
    );
    assert!(
        text.contains("edgewasm_cache_hits_total 1"),
        "second invoke must be a cache hit: {text}"
    );
}

// ---------------------------------------------------------------------------
// Failure paths
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unknown_function_returns_404_envelope() {
    let dir = tempfile::tempdir().unwrap();
    let gw = spawn_gateway(dir.path(), |_| {}).await;
    wait_ready(&gw).await;

    let resp = gw.invoke("nope", b"").await;
    assert_eq!(resp.status(), 404);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "function_not_found");
}

#[tokio::test]
async fn infinite_loop_is_killed_with_504() {
    let dir = tempfile::tempdir().unwrap();
    let gw = spawn_gateway(dir.path(), |cfg| cfg.limits.timeout_ms = 400).await;
    wait_ready(&gw).await;

    gw.upload("loop", &wasm_bytes(WAT_INFINITE_LOOP)).await;
    let t0 = std::time::Instant::now();
    let resp = gw.invoke("loop", b"").await;
    assert_eq!(resp.status(), 504);
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "watchdog must kill the loop quickly"
    );
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "invocation_interrupted");
}

#[tokio::test]
async fn memory_bomb_is_capped_with_500() {
    let dir = tempfile::tempdir().unwrap();
    let gw = spawn_gateway(dir.path(), |cfg| cfg.limits.max_memory_bytes = 128 * 1024).await;
    wait_ready(&gw).await;

    gw.upload("bomb", &wasm_bytes(WAT_MEMORY_BOMB)).await;
    let resp = gw.invoke("bomb", b"").await;
    assert_eq!(resp.status(), 500);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "memory_limit_exceeded");
}

#[tokio::test]
async fn oversized_body_is_rejected_with_413() {
    let dir = tempfile::tempdir().unwrap();
    let gw = spawn_gateway(dir.path(), |cfg| cfg.max_body_bytes = 64).await;
    wait_ready(&gw).await;

    let resp = gw.invoke("whatever", &[b'x'; 128]).await;
    assert_eq!(resp.status(), 413);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "payload_too_large");
}

// ---------------------------------------------------------------------------
// Management endpoints
// ---------------------------------------------------------------------------

#[tokio::test]
async fn delete_unloads_function() {
    let dir = tempfile::tempdir().unwrap();
    let gw = spawn_gateway(dir.path(), |_| {}).await;
    wait_ready(&gw).await;

    gw.upload("echo", &wasm_bytes(WAT_ECHO)).await;
    assert_eq!(gw.invoke("echo", b"").await.status(), 200);

    let resp = gw.delete("echo").await;
    assert_eq!(resp.status(), 200);

    let resp = gw.invoke("echo", b"").await;
    assert_eq!(resp.status(), 404);
}

#[tokio::test]
async fn health_metrics_and_list_endpoints() {
    let dir = tempfile::tempdir().unwrap();
    let gw = spawn_gateway(dir.path(), |_| {}).await;
    wait_ready(&gw).await;

    // health
    let resp = gw
        .client
        .get(format!("{}/healthz", gw.base()))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.bytes().await.unwrap().as_ref(), b"ok");

    // list before any upload
    let resp = gw
        .client
        .get(format!("{}/api/v1/functions", gw.base()))
        .send()
        .await
        .unwrap();
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["functions"], serde_json::json!([]));

    // metrics after one invocation
    gw.upload("echo", &wasm_bytes(WAT_ECHO)).await;
    assert_eq!(gw.invoke("echo", b"").await.status(), 200);
    let text = gw
        .client
        .get(format!("{}/metrics", gw.base()))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    for expected in [
        "edgewasm_invocations_total",
        "edgewasm_cold_start_duration_ns",
        "edgewasm_execution_duration_ms",
        "edgewasm_active_sandboxes",
        "edgewasm_memory_usage_bytes",
        "edgewasm_http_requests_total",
        "edgewasm_cache_hits_total",
    ] {
        assert!(text.contains(expected), "metrics missing {expected}");
    }
}

#[tokio::test]
async fn hot_reload_picks_up_changes() {
    let dir = tempfile::tempdir().unwrap();
    // deploy v1 on disk before startup so the startup scan finds it
    std::fs::write(dir.path().join("func.wasm"), wasm_bytes(WAT_ECHO)).unwrap();
    let gw = spawn_gateway(dir.path(), |_| {}).await;
    wait_ready(&gw).await;

    let resp = gw.invoke("func", b"").await;
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.bytes().await.unwrap().as_ref(), b"hello from wasm");

    // overwrite with v2 and wait for the refresh loop to pick it up
    std::fs::write(dir.path().join("func.wasm"), wasm_bytes(WAT_ECHO_V2)).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let resp = gw.invoke("func", b"").await;
        let status = resp.status();
        let bytes = resp.bytes().await.unwrap();
        if status == 200 && bytes.as_ref() == b"hello from wasm v2" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "hot-reload did not pick up the change"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// ---------------------------------------------------------------------------
// Real sample functions (only when EDGEWASM_MODULES_DIR is set — `make test`)
// ---------------------------------------------------------------------------

/// The real `wasm-modules/` directory, when `make test` provided it.
fn real_modules_dir() -> Option<std::path::PathBuf> {
    std::env::var("EDGEWASM_MODULES_DIR")
        .ok()
        .map(std::path::PathBuf::from)
}

/// When `make test` runs, `EDGEWASM_MODULES_DIR` points at the built example
/// functions; fail loudly if they are missing so CI cannot silently regress.
#[test]
fn modules_dir_contains_built_functions() {
    let Some(dir) = real_modules_dir() else {
        return; // plain `cargo test` — suite is self-contained
    };
    assert!(
        dir.is_dir(),
        "EDGEWASM_MODULES_DIR {dir:?} is not a directory"
    );
    let count = std::fs::read_dir(&dir)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .is_ok_and(|e| e.path().extension().is_some_and(|x| x == "wasm"))
        })
        .count();
    assert!(
        count >= 4,
        "expected the built example functions in {dir:?}, found {count} (run `make build-functions`)"
    );
}

/// Real `echo.wasm`: request metadata + body echoed back as JSON.
#[tokio::test]
async fn real_echo_reflects_request() {
    let Some(dir) = real_modules_dir() else {
        return;
    };
    let gw = spawn_gateway(&dir, |_| {}).await;
    wait_ready(&gw).await;

    let resp = gw.invoke("echo", br#"{"hello":"wasm"}"#).await;
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["method"], "POST");
    assert_eq!(body["func_id"], "echo");
    assert_eq!(body["body"], r#"{"hello":"wasm"}"#);
}

/// Real `json-processor.wasm`: statistics over `values[]`.
#[tokio::test]
async fn real_json_processor_computes_stats() {
    let Some(dir) = real_modules_dir() else {
        return;
    };
    let gw = spawn_gateway(&dir, |_| {}).await;
    wait_ready(&gw).await;

    let resp = gw
        .invoke("json-processor", br#"{"values":[1,2,3,4,5]}"#)
        .await;
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["sum"], 15.0);
    assert_eq!(body["count"], 5);
    assert_eq!(body["average"], 3.0);

    // invalid input → non-zero exit → 502 envelope
    let resp = gw.invoke("json-processor", b"not json").await;
    assert_eq!(resp.status(), 502);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "non_zero_exit");
}

/// Real `infinite-loop.wasm`: the epoch watchdog must answer 504.
#[tokio::test]
async fn real_infinite_loop_is_killed() {
    let Some(dir) = real_modules_dir() else {
        return;
    };
    let gw = spawn_gateway(&dir, |_| {}).await;
    wait_ready(&gw).await;

    let t0 = std::time::Instant::now();
    let resp = gw.invoke("infinite-loop", b"").await;
    assert_eq!(resp.status(), 504);
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "watchdog must kill the loop quickly"
    );
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "invocation_interrupted");
}

/// Real `memory-bomb.wasm`: the 64 MiB StoreLimits cap must answer 500.
#[tokio::test]
async fn real_memory_bomb_is_capped() {
    let Some(dir) = real_modules_dir() else {
        return;
    };
    let gw = spawn_gateway(&dir, |_| {}).await;
    wait_ready(&gw).await;

    let resp = gw.invoke("memory-bomb", b"").await;
    assert_eq!(resp.status(), 500);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "memory_limit_exceeded");
}

/// Real `c-echo.wasm` (freestanding C, built by `make build-functions` when
/// clang is present): stdin → stdout bridge with a two-iovec write.
#[tokio::test]
async fn real_c_echo_bridges_stdin() {
    let Some(dir) = real_modules_dir() else {
        return;
    };
    if !dir.join("c-echo.wasm").exists() {
        eprintln!("skipping: c-echo.wasm not built (clang missing?)");
        return;
    }
    let gw = spawn_gateway(&dir, |_| {}).await;
    wait_ready(&gw).await;

    let resp = gw.invoke("c-echo", b"from-c").await;
    assert_eq!(resp.status(), 200);
    let body = resp.bytes().await.unwrap();
    assert!(
        body.starts_with(b"c-echo:from-c"),
        "c-echo must echo the body after its prefix, got {body:?}"
    );
}

// ---------------------------------------------------------------------------
// Authentication & rate limiting
// ---------------------------------------------------------------------------

/// Gateway with `admin-secret` (admin) and `invoke-secret` (invoke-only).
///
/// Returns the `TempDir` too: it must outlive the test — the gateway's
/// upload path recreates a deleted modules dir but not its `.aot`
/// subdirectory, so dropping the tempdir early breaks invocations.
async fn spawn_authed_gateway(rate_limit_rps: u64) -> (TestGateway, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let gw = spawn_gateway(dir.path(), move |cfg| {
        cfg.auth = edgewasm_gateway::AuthConfig::parse(
            "admin-secret:admin,invoke-secret:invoke",
            rate_limit_rps,
        )
        .expect("keys parse");
    })
    .await;
    wait_ready(&gw).await;
    (gw, dir)
}

/// Missing key → 401 `unauthorized` on every protected route.
#[tokio::test]
async fn auth_requires_a_key() {
    let (gw, _dir) = spawn_authed_gateway(0).await;

    let resp = gw.invoke("echo", b"").await;
    assert_eq!(resp.status(), 401);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "unauthorized");

    // management routes are equally closed
    assert_eq!(gw.list_as("").await.status(), 401);
    assert_eq!(gw.upload("echo", &wasm_bytes(WAT_ECHO)).await.status(), 401);
    assert_eq!(gw.delete("echo").await.status(), 401);
    let metrics = gw
        .client
        .get(format!("{}/metrics", gw.base()))
        .send()
        .await
        .unwrap();
    assert_eq!(metrics.status(), 401);
}

/// `/metrics` is admin-gated: `invoke` keys get 403, `admin` keys scrape.
/// Prometheus operators must send an admin key (see docs/OPERATIONS.md).
#[tokio::test]
async fn metrics_requires_admin_role() {
    let (gw, _dir) = spawn_authed_gateway(0).await;

    // invoke-only key: forbidden (management route)
    let resp = gw.metrics_as("invoke-secret").await;
    assert_eq!(resp.status(), 403);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "forbidden");

    // admin key: full scrape
    let resp = gw.metrics_as("admin-secret").await;
    assert_eq!(resp.status(), 200);
    let text = resp.text().await.unwrap();
    assert!(
        text.contains("edgewasm_http_requests_total"),
        "scrape has metrics"
    );
}

/// Wrong key → 401; the failure is not distinguishable from a missing key.
#[tokio::test]
async fn auth_rejects_wrong_key() {
    let (gw, _dir) = spawn_authed_gateway(0).await;

    let resp = gw.invoke_as("wrong-secret", "echo", b"").await;
    assert_eq!(resp.status(), 401);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "unauthorized");
}

/// Health stays public: orchestrators probe it without credentials.
#[tokio::test]
async fn auth_health_is_public() {
    let (gw, _dir) = spawn_authed_gateway(0).await;
    assert_eq!(
        gw.client
            .get(format!("{}/healthz", gw.base()))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
}

/// An `invoke`-role key may call functions but not manage them.
#[tokio::test]
async fn auth_invoke_key_cannot_manage() {
    let (gw, _dir) = spawn_authed_gateway(0).await;

    // management → 403
    let resp = gw
        .upload_as("invoke-secret", "echo", &wasm_bytes(WAT_ECHO))
        .await;
    assert_eq!(resp.status(), 403);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "forbidden");
    assert_eq!(gw.list_as("invoke-secret").await.status(), 403);

    // invoke of a deployed function → 200
    let admin = gw
        .upload_as("admin-secret", "echo", &wasm_bytes(WAT_ECHO))
        .await;
    assert_eq!(admin.status(), 200);
    let resp = gw.invoke_as("invoke-secret", "echo", b"").await;
    assert_eq!(resp.status(), 200);
}

/// Admin key: full lifecycle.
#[tokio::test]
async fn auth_admin_key_full_access() {
    let (gw, _dir) = spawn_authed_gateway(0).await;

    assert_eq!(
        gw.upload_as("admin-secret", "echo", &wasm_bytes(WAT_ECHO))
            .await
            .status(),
        200
    );
    assert_eq!(
        gw.invoke_as("admin-secret", "echo", b"").await.status(),
        200
    );
    assert_eq!(gw.list_as("admin-secret").await.status(), 200);
    assert_eq!(gw.delete("echo").await.status(), 401); // no key: still 401
    assert_eq!(
        gw.client
            .delete(format!("{}/api/v1/functions/echo", gw.base()))
            .header("X-API-Key", "admin-secret")
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
}

/// Per-key fixed-window rate limit (rps = 2/s, applies to every
/// authenticated request, uploads included).
#[tokio::test]
async fn auth_rate_limits_per_key() {
    let (gw, _dir) = spawn_authed_gateway(2).await;

    // admin deploys the function; that consumes 1 of admin's 2/s budget.
    assert_eq!(
        gw.upload_as("admin-secret", "echo", &wasm_bytes(WAT_ECHO))
            .await
            .status(),
        200
    );

    // invoke-secret fires 5 rapid invokes against a fresh 2/s budget. The
    // first two always succeed (fresh bucket); the fifth is always denied:
    // even if a request lands exactly on a window boundary, 5 requests can
    // span at most two windows, and 2 × 2 = 4 < 5.
    for _ in 0..2 {
        assert_eq!(
            gw.invoke_as("invoke-secret", "echo", b"").await.status(),
            200
        );
    }
    let mut last = 0u16;
    for _ in 0..3 {
        last = gw
            .invoke_as("invoke-secret", "echo", b"")
            .await
            .status()
            .as_u16();
    }
    assert_eq!(last, 429, "5th request in the same second must be limited");
    let body: serde_json::Value = gw
        .invoke_as("invoke-secret", "echo", b"")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(body["error"]["code"], "rate_limited");

    // a different key has its own budget (admin: 1 upload + this invoke)
    assert_eq!(
        gw.invoke_as("admin-secret", "echo", b"").await.status(),
        200
    );
}
