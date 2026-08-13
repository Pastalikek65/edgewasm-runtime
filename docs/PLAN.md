# EdgeWasm-Runtime — Implementation Plan (STEP 2–6)

> Checkpoint flow agreed with the maintainer: one step per review cycle.
> This document is the contract for the remaining steps.

**Goal:** Ship a verified, production-shaped WASM serverless runtime with
sub-ms instantiation on cache misses (first compile of a new module ≈100 ms),
64 MiB sandbox caps, 500 ms deadlines, JSON logs, Prometheus metrics, and an
e2e test suite.

**Stack:** Rust 2024 edition, tokio/hyper gateway, wasmtime + wasmtime-wasi
(version pinned in the workspace manifest; API surface verified against the
vendored crate source during STEP 2).

## Global constraints

- **No `unsafe`** except the single audited AOT-deserialization site
  (`edgewasm-runtime/src/aot.rs`, `#[allow(unsafe_code)]` + safety comment).
- Memory cap default **64 MiB**; timeout default **500 ms** — both configurable.
- `edgewasm-gateway` must not depend on `wasmtime`; `edgewasm-runtime` must
  not depend on `hyper`. Communication only via `edgewasm-core` types.
- Every public item documented (workspace lint `missing_docs`).
- Tests must pass with `cargo test --workspace` and clippy with `-D warnings`.

---

## STEP 2 — Core runtime & sandboxing engine (`edgewasm-runtime`)

**Files:**
- Create: `crates/edgewasm-runtime/src/{engine,wasi,sandbox,limiter,module,metrics}.rs`
- Modify: `crates/edgewasm-runtime/src/lib.rs`
- Test: `crates/edgewasm-runtime/tests/sandbox.rs` (WAT-based, no toolchain needed)

**Key contracts:**
- `RuntimeEngine::new(limits: RuntimeLimits) -> Result<RuntimeEngine>` — owns
  `wasmtime::Engine` + epoch watchdog task.
- `WasiContext::from_request(req: &InvocationRequest, limits) -> Result<WasiCtx>`
- `Sandbox::execute(&self, module: Arc<CompiledModule>, req) -> Result<InvocationResponse>`
- `RuntimeLimits { max_memory_bytes: u64 = 64 MiB, timeout: Duration = 500 ms, epoch_ms: u64, fuel: Option<u64>, max_tables/instances/stack }`

**Steps:**
1. ✅ WAT tests: echo stdin→stdout, infinite-loop kill (epoch + fuel),
   memory bomb → limit error, exit-code mapping, module reuse, metrics.
2. ✅ `engine.rs` (wasmtime 47 config, epochs/fuel per budget) + epoch ticker.
3. ✅ `limiter.rs` (`StoreLimitsBuilder` caps + failure-kind tracking;
   wasmtime 47 `ResourceLimiter` returns `Result<bool>` / counts).
4. ✅ `wasi.rs` (env projection, `p2::pipe::{MemoryInput,MemoryOutput}Pipe`).
5. ✅ `sandbox.rs` (async store, epoch deadline/fuel, `tokio::time::timeout`,
   stdout capture, `proc_exit` intercept, trap-variant classification).
6. ✅ metrics (invocations, execution/cold-start histograms, memory gauge).
7. ✅ `cargo test -p edgewasm-runtime` (19 tests) + clippy `-D warnings` clean. **Checkpoint.**

## STEP 3 — AOT compiler & LRU module cache

**Files:**
- Create: `crates/edgewasm-runtime/src/{aot,cache}.rs`, `crates/edgewasm-runtime/src/module.rs`
- Test: `crates/edgewasm-runtime/tests/cache.rs`

**Key contracts:**
- `aot::compile(engine, bytes) -> Result<CompiledModule>`; artifact
  serialize/deserialize (audited `unsafe` site) + SHA-256 fingerprinting.
- `cache::LruModuleCache::new(capacity_bytes, max_entries)` — thread-safe,
  size-aware LRU; `get(key) -> Option<Arc<CompiledModule>>`, `insert`, `evict`.
- `WasmModule::from_path(path)` — id, bytes, fingerprint (hash + mtime);
  hot-reload invalidation via fingerprint change.

**Steps:**
1. ✅ `module.rs` — `WasmModule` + `Fingerprint` (SHA-256 + mtime),
   `from_path/from_bytes/refresh` (hot-reload detection).
2. ✅ `aot.rs` — compile pipeline, `CompiledModule`, on-disk `AotCache`
   (atomic temp+rename writes, SHA-256 integrity read, stale-artifact
   recovery; the single audited `unsafe` deserialize site).
3. ✅ `cache.rs` — size-aware thread-safe `LruModuleCache`
   (`max_entries` + `max_bytes`, hit/miss counters) and the three-tier
   `FunctionLoader` (LRU → AOT disk → compile) with **per-function
   single-flight** (concurrent cold misses compile exactly once).
4. ✅ Wired into `lib.rs` + deps (`sha2`, `tempfile`).
5. ✅ Review hardening: workspace `unsafe_code` restored to hard `forbid`,
   relaxed to `deny` in this one crate only; `AotCache::store` hardened
   (unique temp name + fsync + rename, temp cleanup on failure); safety
   note made precise; `size_bytes` documented as bytecode proxy.
6. ✅ `tests/cache.rs` (13 tests): fingerprint change, hit/miss/eviction by
   count and bytes, AOT disk roundtrip, loader cold→hot, single-flight
   coalescing (1 compile / 15 hot under a 16-thread burst), restart
   persistence, concurrency. **Checkpoint.**

## STEP 4 — HTTP gateway & data binding (`edgewasm-gateway` + `edgewasm-cli`)

**Files:**
- Create: `crates/edgewasm-gateway/src/{server,router,registry,handlers,metrics,util}.rs`
- Create: `crates/edgewasm-cli/src/{cli,serve,compile,list}.rs`, rewrite `main.rs`
- Test: `crates/edgewasm-gateway/tests/{e2e,registry}.rs` + router unit tests

**Key contracts:**
- `route(method, path) -> Result<Route>` with `is_valid_func_id` (charset +
  path-traversal rejection); routes: `POST` invoke / `PUT` upload / `DELETE`
  delete on `/api/v1/functions/{id}`, `GET` list, `/metrics`, `/healthz`.
- `FunctionRegistry::scan/upload/delete/refresh/list` — fingerprint-based
  hot-reload; delete unloads LRU entries + AOT artifacts (`Loader::evict`).
- `serve(cfg)` / `serve_listener(cfg, listener, shutdown)` — hyper accept
  loop, `--max-concurrent` backpressure (`503 sandboxes_busy`), graceful
  `SIGINT`/`SIGTERM`, background hot-reload scanner.
- CLI: `edgewasmd serve|compile|list` (clap derive, `EDGEWASM_*` env
  fallbacks, `--log-format text|json`).

**Steps:**
1. ✅ `router.rs` — path→`Route` table + validation, 5 unit tests.
2. ✅ `registry.rs` — scan/upload/delete/refresh (parking_lot lock — no
   poisoning risk in a long-lived daemon), 7 unit tests.
3. ✅ `handlers.rs` — invoke pipeline (bounded body → concurrency permit →
   resolve → sandbox → response), JSON error envelopes, `204` on empty
   stdout, `/metrics` text exposition of the shared registry.
4. ✅ `server.rs` — hyper-util auto accept loop, refresh task, graceful
   shutdown (`serve_listener` for tests on ephemeral ports).
5. ✅ `cli` — `serve` (limits from flags), `compile` (AOT artifact), `list`.
6. ✅ `tests/e2e.rs` — 11 HTTP tests: invoke roundtrip, stdin bridge, cache
   hit/miss metrics, 404/504/500/413 paths, delete, hot-reload, health/
   metrics/list; smoke-tested against `wasm-modules/` (healthz 200, list,
   metrics, sub-ms invocations, JSON logs). **Checkpoint.**

## STEP 5 — E2E testing & sample functions

**Files:**
- Modify: `examples/functions/*` (real implementations; plain **bin** crates
  so they emit the WASI `command` ABI with an exported `_start`)
- Create: `crates/edgewasm-cli/examples/bench.rs`

**Steps:**
1. ✅ Real functions (`fn main()`, `wasm32-wasip1`): `echo` (request
   metadata via `EDGEWASM_*`/`HTTP_*` env vars + body via stdin → JSON),
   `json-processor` (serde_json statistics over `values[]`; invalid input →
   stderr + `exit(1)` → `502`), `infinite-loop` (→ `504` in <600 ms),
   `memory-bomb` (8 MiB chunks → `500 memory_limit_exceeded`).
2. ✅ `tests/e2e.rs`: 16 tests incl. **50-way concurrent invocations** with
   gauge-hygiene assertion, plus env-gated tests (`EDGEWASM_MODULES_DIR`,
   run by `make test`) asserting the **real built functions** end-to-end.
3. ✅ Bench harness (`examples/bench.rs`, `make bench`): in-process gateway,
   warm-up (early-exit on deterministic failures), sliding-window
   concurrency, p50/p95/p99 per function, cold-start tail (first-invoke
   wall clock **and** the `edgewasm_cold_start_duration_ns` histogram
   average), RSS via `/proc/self/status`. The probe is deleted after each
   run (no `bench-cold-*` residue; stale ones are filtered on discovery).
4. ✅ Verified: real-function smoke test over HTTP, `make test` (env-gated
   real-function assertions included), `make bench` report. **Checkpoint.**
5. ✅ Robustness fuzzing: `tests/fuzz.rs` runs 150 deterministic
   wasm-smith modules through compile + sandbox execution and asserts the
   host never panics, never hangs, and never leaks the active-sandbox
   gauge (fixed seeds → reproducible).
6. ✅ Freestanding C example (`examples/functions/c-echo`, built by
   `make build-functions` with a stock `clang`) + env-gated e2e coverage.
   Surfaced a real dependency bug: upstream `wasmtime-wasi` 47.0.3 p1
   `fd_read`/`fd_write` honor only the first non-empty iovec (silent
   truncation of `writev`/`readv`). Fixed by vendoring the crate with a
   one-function patch (`[patch.crates-io]`, see `vendor/wasmtime-wasi/PATCH.md`)
   and guarded by regression tests
   (`tests/sandbox.rs::multi_iovec_*`). Revisit on wasmtime upgrade.

## STEP 6 — Enterprise documentation

**Files:** `README.md` (final), `docs/BENCHMARKS.md`, `docs/FUNCTION_GUIDE.md`
(Rust + C/wasi-sdk recipes), `docs/OPERATIONS.md` (deployment, tuning).

**Steps:**
1. ✅ `docs/BENCHMARKS.md`: methodology (harness behavior, environment,
   claims-vs-measurements table) + recorded results (p50/p95/p99, cold-start
   wall clock vs histogram average, RSS) with honest noise caveats.
2. ✅ `docs/FUNCTION_GUIDE.md`: the data-binding contract (stdin/stdout/env,
   exit-code → HTTP mapping, sandbox boundaries), Rust recipe (bin crate,
   `wasm32-wasip1`, size profile), C recipe (wasi-sdk, freestanding verified),
   deploy/undeploy API, best practices.
3. ✅ `docs/OPERATIONS.md`: deployment (binary, systemd unit, container,
   cross-compile, k8s), full flag/env/default reference, tuning table,
   metrics dictionary, error-envelope codes, security model + edge duties
   (TLS/auth), day-2 recipes (warm rolling upgrade, backup, recovery).
4. ✅ `README.md` final polish (status table complete, docs links live);
   bench harness self-cleans its cold-start probe (no `bench-cold-*` residue).
5. ✅ Final verification: `make test` (10 suites), `make bench` report,
   clippy `-D warnings`, fmt. **Project complete.**

---

## Verification commands (run at every checkpoint)

```sh
make check          # cargo check --workspace --all-targets
make lint           # clippy -- -D warnings
make fmt-check      # rustfmt --check
make test-unit      # unit tests (no wasm toolchain required)
make build-functions && make test   # full suite incl. e2e
```
