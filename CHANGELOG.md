# Changelog

All notable changes to EdgeWasm-Runtime are documented here. The format is
based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this
project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- **API-key authentication** (`EDGEWASM_API_KEYS`): `key[:role]` pairs,
  SHA-256 digests only, roles gate management vs invocation (401/403).
- **Per-key rate limiting** with two backends:
  - `local` (default): in-process fixed window.
  - `redis` (`--rate-limit-backend redis`): distributed fixed window via an
    atomic Lua INCR+EXPIRE script; fail-closed (503 on backend outage).
  - Metric `edgewasm_rate_limited_total`.
- **Freestanding C function support**: `examples/functions/c-echo` compiles
  with clang and no libc; `make build-functions` builds it when clang is
  present; env-gated e2e test covers it.
- **Vendored wasmtime-wasi 47.0.3 patch** fixing multi-iovec
  `fd_read`/`fd_write` (upstream issue #8037, still open): readv/writev
  semantics honored in order; regression tests in `sandbox.rs`.
- **wasm-smith robustness fuzzing** (`tests/fuzz.rs`): 150 deterministic
  modules per run, host invariants (no panic, no hang, no sandbox leak).
- **Kubernetes manifests** (`deploy/k8s/`): Namespace, ConfigMap, Secret,
  Deployment, Service, Ingress (TLS), HPA, optional Redis.
- **CI**: fmt + clippy (workspace and vendored crate), full test suite with
  clang for C examples, musl cross-builds (x86_64 + aarch64).
- **Documentation**: `BENCHMARKS.md`, `FUNCTION_GUIDE.md`, `OPERATIONS.md`.

### Changed

- Gateway auth path is async (`AuthConfig::allow` is `async fn`) to support
  the Redis backend.
- `/metrics` requires an admin API key when auth is enabled (documented in
  OPERATIONS.md with a Prometheus scrape config).
- Dockerfile copies `vendor/` so the patched wasmtime-wasi builds in-image.

### Fixed

- pwrite-at-offset semantics in the vendored `fd_write_impl` (the patch
  initially ignored the `FdWrite::At(offset)` payload).
- Docker build would fail: the `[patch.crates-io]` path was not copied into
  the builder stage.

### Security

- Rate limiter fails **closed**: unreachable Redis at startup is a hard
  error; mid-flight outage answers 503 instead of admitting unbounded
  traffic.

## [0.1.0] - 2026-08-13

Initial implementation of the complete blueprint (steps 1–6):

- Core runtime: wasmtime 47 engine, WASI preview 1 binding, StoreLimits
  (64 MiB), epoch + fuel watchdog (500 ms deadline).
- AOT compilation (Cranelift, crash-safe on-disk artifact cache) + LRU
  in-memory module cache with single-flight loading.
- Hyper/tokio gateway: router, registry with hot-reload, JSON error
  envelopes, Prometheus metrics, graceful shutdown, backpressure.
- `edgewasmd` CLI: `serve`, `compile`, `list`.
- Sample functions: `echo`, `json-processor`, `infinite-loop`,
  `memory-bomb`.
- Test suite: unit + e2e (50-way concurrency), bench harness (`make bench`).
