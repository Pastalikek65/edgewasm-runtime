# EdgeWasm-Runtime — Architecture & Blueprint (STEP 1)

> **Status:** STEPS 1–5 complete — blueprint, build configuration, the
> sandbox engine (§7), the AOT/LRU compile-cache pipeline (§8), the hyper
> gateway + `edgewasmd` CLI (§5–6, §10), and real sample functions with a
> benchmark harness (§5.2, §14; verified by the HTTP e2e suite and
> `make bench`). STEP 6 is tracked in [PLAN.md](PLAN.md).

A production-grade, open-source, ultra-fast **WebAssembly-powered Serverless
Execution Platform**. It executes untrusted user-compiled WASM modules in
isolated sandboxes targeting **sub-millisecond instantiation on cache
misses (<2 ms)** and a **minimal RAM footprint (<15 MB base RSS)**.

---

## 1. Goals

| Goal | Target | Mechanism |
|------|--------|-----------|
| Cold-start latency | **~0.3 ms** measured on hot path (zero-compilation instantiation); first compile of a new module ≈100 ms | AOT compilation at upload + in-memory LRU of compiled modules |
| Base memory footprint | **<15 MB RSS** per instance | Single wasmtime `Engine`, no per-function process, static musl binary |
| Per-invocation memory cap | **64 MiB** (configurable) | wasmtime `StoreLimits` hard cap |
| Execution deadline | **500 ms** wall clock (configurable) | epoch-interruption watchdog + tokio timeout belt-and-braces |
| Determinism | Infinite loops / memory bombs cannot hang the host | fuel or epoch metering, no host threads blocked |
| Observability | JSON logs + Prometheus | `tracing` + `prometheus` crate, `/metrics` endpoint |

## 2. Non-goals (v1)

- **Hard multi-tenant isolation:** one process hosts many functions; the
  sandbox prevents escape into the host, but the deployment model assumes a
  single trust domain per node (multi-tenant isolation is a roadmap item
  building on this sandbox).
- **WASI preview 2 / component model:** the v1 runtime executes **preview 1**
  core modules (`command` ABI, `_start`). P2/component support is a roadmap
  item; the `wasi` module isolates this so it can be added without touching
  the gateway.
- **Distributed scheduling / auto-scaling:** v1 is a single-node engine that
  plugs behind any L7 load balancer.
- **Native code execution:** only WASM bytecode is ever executed.

## 3. High-level architecture

```mermaid
flowchart LR
    subgraph Client
        HTTP[HTTP / gRPC client]
    end
    subgraph EdgeWasm ["edgewasmd (single binary)"]
        GW[gateway: hyper/tokio\nrouter + registry]
        REG[FunctionRegistry\nhot-reload / upload]
        CACHE[LRU compiled-module cache]
        AOT[AOT compiler\n+ disk artifact cache]
        SBX["sandbox: wasmtime Store\nWASI p1 + StoreLimits\nepoch/fuel watchdog"]
        MET[Prometheus /metrics]
        LOG[tracing JSON logs]
    end

    HTTP -->|"POST /api/v1/functions/{id}"| GW
    GW --> REG
    REG -->|"get/refresh"| CACHE
    CACHE -->|"miss"| AOT
    AOT --> CACHE
    REG --> SBX
    SBX --> MET
    SBX --> LOG
    MET -.->|"scrape"| HTTP
```

**Layering rule:** `gateway` never touches wasmtime; `runtime` never touches
HTTP. They communicate exclusively through `edgewasm-core` types
(`InvocationRequest` / `InvocationResponse` / `Error`).

## 4. Repository layout

The requested Go-style tree (`cmd/`, `pkg/core`, `pkg/runtime`, `pkg/gateway`,
`examples/`) is mapped to an idiomatic Rust **workspace** — one crate per
package, enforced module boundaries, single dependency lockfile:

```
edgewasm-runtime/
├── Cargo.toml                    # workspace manifest (strict lints, pinned deps)
├── rust-toolchain.toml           # stable toolchain + wasm32-wasip1 target
├── Makefile                      # build/test/lint/cross-compile/container
├── Dockerfile                    # multi-stage musl → distroless static
├── .github/workflows/ci.yml      # fmt, clippy, tests, cross-compile
├── crates/
│   ├── edgewasm-core/            #  ~ pkg/core — shared types/config/errors
│   │   └── src/{lib,error,types,version}.rs
│   ├── edgewasm-runtime/         #  ~ pkg/runtime — engine, sandbox, cache
│   │   └── src/{engine,wasi,sandbox,limiter,module,aot,cache,metrics,config,error}.rs
│   ├── edgewasm-gateway/         #  ~ pkg/gateway — hyper server, router, registry
│   │   ├── src/{server,router,registry,handlers,metrics,util}.rs
│   │   └── tests/{e2e,registry}.rs   # HTTP + registry integration suites
│   └── edgewasm-cli/             #  ~ cmd/ — the `edgewasmd` binary
│       └── src/{cli,serve,compile,list}.rs
├── examples/functions/           # sample user functions (wasm32-wasip1)
│   ├── json-processor/           #    JSON in → JSON out (STEP 5)
│   ├── echo/                     #    request echo (STEP 5)
│   ├── infinite-loop/            #    watchdog proof (STEP 5)
│   └── memory-bomb/              #    memory-cap proof (STEP 5)
├── wasm-modules/                 # runtime scan dir (gitignored *.wasm)
└── docs/
    ├── ARCHITECTURE.md           # ← this document
    ├── PLAN.md                   # implementation plan for steps 2–6
    ├── BENCHMARKS.md             # methodology + results (STEP 6)
    └── FUNCTION_GUIDE.md         # writing functions in Rust/C (STEP 6)
```

## 5. Request lifecycle

```mermaid
sequenceDiagram
    autonumber
    participant C as HTTP Client
    participant G as Gateway (hyper)
    participant R as FunctionRegistry
    participant L as LRU Module Cache
    participant A as AOT Compiler
    participant S as WASM Sandbox (wasmtime)
    participant M as Metrics / Logger

    C->>G: POST /api/v1/functions/{func_id}\n(headers + body)
    G->>G: parse path → func_id
    G->>R: resolve(func_id)
    alt function unknown
        R-->>G: Err(FunctionNotFound)
        G-->>C: 404 {"code":"function_not_found"}
    end
    G->>R: load_or_refresh(func_id, fingerprint)
    R->>R: fingerprint changed? (hot-reload)
    R->>L: get(module_id, fingerprint)
    alt cache hit
        L-->>R: Arc<CompiledModule>  (zero recompilation)
    else cache miss
        R->>A: compile(wasm_bytes)
        A->>A: optional disk artifact (re)use
        A-->>R: CompiledModule
        R->>L: insert (LRU eviction)
    end
    R-->>G: Arc<CompiledModule>
    G->>S: spawn invocation (semaphore permit)
    S->>S: WasiCtxBuilder: env = method/path/headers,\nstdin pipe ← body
    S->>S: Store::new_async + StoreLimits (64 MiB)\n+ set_epoch_deadline / fuel
    S->>S: func.call_async()  (stdout pipe capture)
    S-->>G: InvocationResponse { status, body, stderr }
    G->>M: cold_start, execution_duration_ms,\nactive_sandboxes, memory_usage_bytes
    G-->>C: HTTP response (200 / 504 / 5xx)
```

### 5.1 Same flow, ASCII

```
 HTTP Client            Gateway              Registry            LRU Cache            Sandbox
     │  POST /api/v1/functions/{id}             │                    │                    │
     │───────────────────────────────────────▶  │                    │                    │
     │                                         │ resolve(func_id)    │                    │
     │                                         │──────┐              │                    │
     │                                         │◀─────┘ (404 if unknown)                   │
     │                                         │ load_or_refresh     │                    │
     │                                         │────────────────────▶│                    │
     │                                         │      get(fingerprint)│                    │
     │                                         │─────────────────────▶│                    │
     │                                         │◀── Arc<Compiled> ────│  (miss → AOT      │
     │                                         │                      │   compile → LRU) │
     │                                         │                      │                    │
     │                                         │  Arc<CompiledModule> │                    │
     │                                         │──────────────────────────────────────────▶│
     │                                         │            call_async (epoch+limits)      │
     │                                         │◀──────────────── InvocationResponse ──────│
     │◀───── HTTP 200 {stdout} / 504 / 5xx ─────────────────────────────────────────────────│
```

## 6. Data binding contract (HTTP ⇄ WASM)

The gateway projects the HTTP request into the sandbox **without any custom
ABI** — only standardized WASI facilities are used:

| HTTP concept | WASI mapping |
|--------------|--------------|
| Request body | `stdin` pipe (`MemoryInputPipe`) |
| Response body | `stdout` pipe (`MemoryOutputPipe`) |
| Method / path / query | env vars: `EDGEWASM_METHOD`, `EDGEWASM_PATH`, `EDGEWASM_QUERY`, `EDGEWASM_FUNC_ID`, `EDGEWASM_VERSION` |
| Headers | env vars: `HTTP_<UPPER_SNAKE>` (e.g. `HTTP_X_CUSTOM`), plus `HTTP_CONTENT_TYPE` |
| stderr | captured, structured-logged; never in the HTTP body |
| Exit code | `0` → `200` (empty stdout → `204`); non-zero → `502` |

User functions are plain WASI programs: **read stdin, write stdout, exit 0**.
This keeps the function SDK surface to zero — any `wasm32-wasip1` binary works
(Rust `cdylib` with `_start`, C with `wasi-sdk`, Zig, TinyGo, …). Full POSIX
`readv`/`writev` semantics are honored: multi-iovec reads and writes land **in
order**. (Upstream `wasmtime-wasi` 47.0.3 truncates these to the first iovec;
the runtime vendors a one-function fix — see
`vendor/wasmtime-wasi/PATCH.md`. Checked 2026-08-13: 47.0.3 is the latest
release and upstream issue #8037 is still open, so the patch still applies.)

## 7. Execution engine design (STEP 2)

```mermaid
flowchart TB
    subgraph Sandbox ["per-invocation sandbox (one Store, one StoreLimits)"]
        M[Module: Arc<wasmtime::Module>] --> ST[Store::new_async]
        ST --> LIM[StoreLimits\nmemory ≤ 64 MiB\ntables / instances / stack]
        ST --> EP[epoch deadline = 1]
        ST --> FUEL[optional fuel budget]
        ST --> WASI[WasiCtx: env / stdin / stdout]
        ST --> EXEC[func.call_async]
    end
    WATCH[epoch watchdog thread\nEngine::increment_epoch every N ms] -.-> EP
    TMO[tokio::time::timeout(500 ms)] -.-> EXEC
    EXEC --> OUT[InvocationResponse]
```

- **Epochs are the primary kill switch** (hard wall-clock bound even if the
  module blocks in a syscall loop); a background thread bumps the engine epoch
  on a fixed cadence. Configurable per deployment.
- **Fuel is an alternative/complementary mode** (deterministic instruction
  budget). One mechanism is active per invocation, selected by config —
  wasmtime does not allow both on one `Store`.
- **Wall-clock `tokio::time::timeout`** provides the outer async guarantee and
  releases the semaphore permit even in degenerate cases.
- **Memory** is capped by `StoreLimits` (`memory_size`, `table_elements`,
  `instances`, `memories`); the limiter also reports live usage for the
  `memory_usage_bytes` metric.

## 8. Compilation & caching pipeline (STEP 3) — implemented

```mermaid
flowchart LR
    M[WasmModule\nbytes + fingerprint] -->|compile| AOT[AOT compile\nwasmtime::Module]
    A -->|serialize| DISK[(AotCache\n--aot-dir/*.wasm.bin)]
    A --> MEM[LRU in-memory\nArc<CompiledModule>]
    DISK -->|deserialize| A2[zero-compile\non restart]
    A2 --> MEM
    MEM --> HIT[instantiate → sandbox]
```

1. **Fingerprinting (`module.rs`):** `WasmModule::from_path/from_bytes`
   computes a `Fingerprint` = **SHA-256 of the bytecode + mtime**; `refresh()`
   re-reads the file and detects byte changes for hot-reload invalidation.
2. **AOT compile (`aot.rs`):** wasmtime compiles bytecode to native machine
   code on first use; `CompiledModule` wraps the `Arc<wasmtime::Module>`.
   `AotCache` persists the serialized artifact to disk (`--aot-dir`,
   `*.ewrpc`) with **crash-safe atomic writes** (uniquely named temp file +
   `fsync` + rename), fingerprint-gated reads, and stale-artifact recovery
   (corrupt/version-skewed files are discarded and recompiled).
3. **LRU in-memory cache (`cache.rs`):** `LruModuleCache` is a thread-safe,
   size-aware cache bounded by `(max_entries, max_bytes)`; entries are
   `Arc<CompiledModule>` keyed by `(func_id, fingerprint)`; hits are
   zero-compilation instantiation (measured ~0.3 ms; the <2 ms target).
4. **Loader pipeline:** `FunctionLoader::load()` serves the hot path in
   three tiers — **LRU hit → AOT disk artifact → fresh compile** — so a
   process restart skips compilation entirely. **Per-function single-flight**
   serializes the cold path: a burst of N concurrent misses for the same
   function triggers exactly one compile, the other N−1 waiters are served
   from the freshly populated cache.
5. **Hot-reload:** fingerprint changes at the configured interval trigger
   recompile; `PUT /api/v1/functions/{func_id}` will recompile immediately,
   `DELETE` unloads (wired in STEP 4).

Test coverage (`tests/cache.rs`, 13 tests): fingerprint change detection,
LRU hit/miss/eviction (by count and by byte budget), AOT disk roundtrip
(serialize → new engine → deserialize), loader cold→hot transition, restart
persistence, and concurrent access under threads.

## 9. Concurrency model

- **Task per connection** on the tokio runtime (multi-threaded worker pool,
  hyper-util `auto` builder); one accept loop fans out connections.
- **`active_sandboxes` semaphore** (`--max-concurrent`, default 64) bounds
  concurrent in-flight executions — excess requests immediately receive
  `503 sandboxes_busy` (bounded work, no unbounded queue).
- Sandbox execution is **async** (`call_async`), so the runtime never blocks
  an executor thread while a function runs.
- The **hot-reload scanner** runs on a configurable interval
  (`--refresh-ms`); it never touches the per-request hot path.

## 10. Observability — implemented

| Metric | Type | Description |
|--------|------|-------------|
| `edgewasm_invocations_total{function,status}` | Counter | invocations by outcome |
| `edgewasm_cold_start_duration_ns{function}` | Histogram | sandbox instantiation cost of cold invocations (true cold start = compilation + this; see §14) |
| `edgewasm_execution_duration_ms{function}` | Histogram | sandboxed run time |
| `edgewasm_active_sandboxes` | Gauge | in-flight invocations |
| `edgewasm_memory_usage_bytes{function}` | Gauge | live sandbox memory |
| `edgewasm_cache_hits_total` / `edgewasm_cache_misses_total` | Counter | LRU effectiveness (from `LoadOutcome`) |
| `edgewasm_http_requests_total{route,status}` | Counter | gateway traffic |

All metrics are registered into a **single** [`Registry`] exposed at
`GET /metrics` (Prometheus text format).

Logs are structured JSON via `tracing` (`--log-format json`), one event per
invocation with `func_id`, `duration_ms`, `cold_start`, `status`.

## 11. Error & status mapping

| Outcome | HTTP | JSON envelope code |
|---------|------|--------------------|
| Success | 200 (204 if empty body) | — |
| Unknown function | 404 | `function_not_found` |
| Timeout / watchdog interrupt | 504 | `invocation_timeout` / `invocation_interrupted` |
| Memory limit exceeded | 500 | `memory_limit_exceeded` |
| Compile failure | 502 | `compile_failed` |
| Non-zero exit | 502 | `non_zero_exit` |
| Sandbox resource limit | 500 | `resource_limit_exceeded` |
| Backpressure queue full | 503 | `sandboxes_busy` |
| Missing or invalid API key | 401 | `unauthorized` |
| Key lacks the required role | 403 | `forbidden` |
| Per-key rate limit exceeded | 429 | `rate_limited` |
| Rate-limit backend down | 503 | `rate_limiter_unavailable` |

Auth rows only apply when API keys are configured; see
[`crates/edgewasm-gateway/src/auth.rs`](../crates/edgewasm-gateway/src/auth.rs)
and `docs/OPERATIONS.md` §Security. `/healthz` is always public.

## 12. Security model

- Untrusted wasm runs inside wasmtime's sandbox: **no host access** except
  explicitly preopened dirs (none by default), env vars we inject, and pipes.
- `unsafe` is **hard-forbidden workspace-wide** (`forbid` lint); the single
  audited AOT deserialization site relaxes the lint to `deny` in exactly one
  crate (see `crates/edgewasm-runtime/Cargo.toml`). Artifact names embed the
  SHA-256 of the source bytecode they were compiled from, so stale or
  version-mismatched artifacts can never be loaded; the artifact directory is
  server-owned state outside the sandbox threat model (see `aot.rs` safety
  note).
- **API-key authentication** (optional but the production default):
  `EDGEWASM_API_KEYS` configures `key[:role]` pairs; the gateway stores and
  compares only SHA-256 digests (no key material in memory or logs), roles
  gate management routes (`admin`) vs invocation (`invoke`), and a per-key
  fixed-window rate limiter caps abuse (429). `/healthz` remains public.
  The limiter is `local` (in-process) by default; `--rate-limit-backend
  redis` switches it to a distributed fixed window in Redis (atomic Lua
  INCR+EXPIRE, single round trip), giving shared per-key budgets across
  replicas. The Redis backend fails closed: unreachable at startup is a
  hard error, and an outage mid-flight answers `503 rate_limiter_unavailable`
  (see `auth.rs` and `docs/OPERATIONS.md`).
- Hard caps on memory, tables, instances, stack depth and execution time.
- **Robustness fuzzing:** `tests/fuzz.rs` feeds the sandbox 150
  deterministic wasm-smith-generated modules per run and asserts the host
  never panics, never hangs (per-iteration budget), and never leaks an
  active sandbox. Every module outcome (validation/instantiation failure,
  memory-cap trap, epoch deadline kill) is legal; the invariant is host
  stability. Seeds are fixed, so failures reproduce. Run:
  `cargo test -p edgewasm-runtime --test fuzz`.
- Non-root container, distroless runtime image.

## 13. Deployment topologies

- **Single node:** `edgewasmd serve` behind an L7 LB/TLS terminator.
- **Kubernetes:** Deployment + Service; `/metrics` for HPA; artifacts dir on
  a PVC for AOT-cache persistence across restarts.
- **Edge/CDN:** static binary fits any unikernel/microVM footprint (<15 MB).

## 14. Benchmarking methodology

The harness is live: `make bench` (`crates/edgewasm-cli/examples/bench.rs`)
spins up the gateway in-process on an ephemeral port and measures, per
function: warm-up (early-exit on deterministic failures), p50/p95/p99
end-to-end latency at `--concurrency` in-flight requests, the cold-start
**tail** (first-invoke wall clock = compile + instantiate + execute, and the
`edgewasm_cold_start_duration_ns` histogram average = pure instantiation),
and RSS (`VmRSS`). The cold-start probe is unloaded via the delete API when
the run finishes, so `bench-cold-*` files never leak into the modules
directory (and stale ones are filtered out of discovery). Recorded results
and the formal methodology land in `docs/BENCHMARKS.md` (STEP 6).

## 15. Glossary

| Term | Meaning |
|------|---------|
| AOT | Ahead-of-time compilation of wasm → native machine code |
| WASI p1 | WebAssembly System Interface, preview 1 (`command` ABI, `_start`) |
| StoreLimits | wasmtime resource limiter (memory/tables/instances) |
| Epoch | wasmtime cooperative wall-clock interruption mechanism |
| Fuel | wasmtime deterministic instruction-count budget |
| LRU | Least-recently-used cache eviction policy |
