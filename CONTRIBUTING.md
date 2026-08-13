# Contributing to EdgeWasm-Runtime

Thanks for taking the time to contribute. This project is small on purpose:
a focused runtime with a strict engineering bar. Keep that bar when you add
to it.

## Ground rules

- **No `unsafe`.** It is hard-forbidden workspace-wide (`forbid`). The one
  audited exception is the AOT artifact deserialization site, which relaxes
  the lint to `deny` inside a single crate — do not widen it.
- **No panics on the request path.** Never add a new `.unwrap()`/`.expect()`
  where a caller-controlled input could trigger it. Prefer propagating
  errors into the `edgewasm_core::types::Error` taxonomy.
- **Keep the data-binding contract.** Functions are plain WASI programs:
  stdin in, stdout out, exit 0. Do not invent a custom ABI.
- **Everything is measured.** If you touch performance-relevant code, run
  `make bench` and note the delta. Claims go into `docs/BENCHMARKS.md` with
  methodology, not into commit messages.

## Getting started

```sh
# toolchain (rust-toolchain.toml pins stable + wasm32-wasip1 + fmt + clippy)
rustup toolchain install stable

# build everything (host)
make build

# full test suite (builds the sample functions first; e2e needs the
# wasm32-wasip1 target)
make test

# lint and format gates (CI runs these)
make lint        # cargo clippy --workspace --all-targets -- -D warnings
make fmt-check   # cargo fmt --all -- --check
```

The full gate before any PR:

```sh
make test && make lint && make fmt-check
```

Optionally, the wasm-smith robustness fuzzer:

```sh
cargo test -p edgewasm-runtime --test fuzz
```

## Project layout

```
crates/
  edgewasm-core/     shared types, config, error taxonomy
  edgewasm-runtime/  wasmtime engine, WASI binding, sandbox, LRU cache, AOT
  edgewasm-gateway/  hyper gateway, router, registry, auth, metrics
  edgewasm-cli/      edgewasmd binary (serve / compile / list)
examples/functions/  sample user functions (Rust + freestanding C)
vendor/wasmtime-wasi/ patched copy of wasmtime-wasi 47.0.3 (see PATCH.md)
docs/                architecture, plan, benchmarks, function guide, ops
deploy/              Kubernetes manifests
```

Read [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) before touching crates —
it documents the contracts (error → HTTP mapping, metric names, sandbox
limits) that tests depend on.

## Vendored dependency warning

`vendor/wasmtime-wasi/` is a byte-identical copy of the crates.io release
plus one documented patch (multi-iovec `fd_read`/`fd_write`; upstream issue
#8037 still open). Treat it as read-only:

- Never edit it without updating `PATCH.md` and the regression tests in
  `crates/edgewasm-runtime/tests/sandbox.rs`.
- If you bump the wasmtime dependency, first verify whether the upstream fix
  landed (search issue #8037). If it did, delete the vendor directory and
  the `[patch.crates-io]` block — the multi-iovec tests will confirm.

## Testing new gateway behavior

The gateway suite (`crates/edgewasm-gateway/tests/e2e.rs`) spawns a real
gateway on an ephemeral port and drives it over HTTP. The auth and
rate-limiting tests follow a fixed pattern (`spawn_authed_gateway`); keep
assertions deterministic — for wall-clock windows use upper bounds, not
exact counts (see `local_allow_still_works_async`).

Tests that need a live Redis are gated on `EDGEWASM_TEST_REDIS_URL` and
skip when unset, so the default suite never requires Redis:

```sh
redis-server --daemonize yes
EDGEWASM_TEST_REDIS_URL=redis://127.0.0.1:6379 cargo test -p edgewasm-gateway --lib
```

## Submitting changes

1. Open an issue or pick an existing one; say what you are changing and why.
2. Make the change with tests, run the full gate, and update docs that
   describe behavior (flag tables, error codes, metric names) in the same
   commit.
3. Open a pull request. CI runs fmt, clippy (including the vendored crate),
   the full test suite, and the musl cross-builds.

Keep commits focused and messages about the *why* (see the git history for
the style). One logical change per PR is preferred.
