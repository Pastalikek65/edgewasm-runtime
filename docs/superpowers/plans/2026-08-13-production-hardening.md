# Production Hardening Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Take EdgeWasm-Runtime from "spec complete" to "production-ready repo" — version control, Kubernetes deploy manifests, vendored-crate cleanup, distributed (Redis) rate limiting, and an evidence-based wasmtime upgrade decision.

**Architecture:** Five independent tasks, each ending in a green verification gate and a commit: (1) `git init` + baseline commit (includes a Dockerfile vendor-copy fix), (2) remove dead code from the vendored wasmtime-wasi patch + verify the upstream bug is still unfixed, (3) `deploy/k8s/` manifests (Secret, Ingress TLS, HPA) + OPERATIONS.md updates, (4) async rate-limit backend abstraction with a Redis fixed-window implementation behind the existing local one, (5) evaluate the latest wasmtime release and keep or drop the vendor patch based on evidence.

**Tech Stack:** Rust 2024 workspace (tokio/hyper/wasmtime 47.0.3), `redis` crate (async `ConnectionManager`), Kubernetes manifests (plain YAML, no kustomize), git.

## Global Constraints

- Verification gate for EVERY task: `cargo test --workspace` green, `cargo clippy --workspace --all-targets -- -D warnings` clean, `cargo fmt --all -- --check` clean.
- The vendored `vendor/wasmtime-wasi/` (47.0.3 + multi-iovec patch) is committed to git and stays byte-identical to upstream 47.0.3 except the documented patch in `PATCH.md`, unless Task 5 upgrades it.
- Regression tests `sandbox.rs::multi_iovec_stdout_is_fully_written` and `multi_iovec_stdin_read_fills_all_buffers` must keep passing — they prove the iovec fix.
- Every new CLI flag gets an env var, a default, and a row in `docs/OPERATIONS.md`'s flag table.
- Docs stay consistent with code; no em-dashes in new prose (stop-slop); direct active sentences.
- Do not alter `rust-toolchain.toml` or MSRV metadata unless Task 5 requires it and the change is documented.
- `Cargo.lock` is committed (workspace has a binary).

---

### Task 1: Git repository initialization + baseline commit

**Files:**
- Modify: `Dockerfile` (add `COPY vendor ./vendor`)
- Create: `.git/` via `git init`

**Interfaces:**
- Produces: a repository whose HEAD contains the entire current tree (vendor, docs, crates, examples, Cargo.lock), with `target/`, `wasm-modules/*.wasm`, `*.ewrpc`, `.env` excluded via the existing `.gitignore`.

- [ ] **Step 1: Fix the Dockerfile vendor-copy bug**

The root `Cargo.toml` has `[patch.crates-io] wasmtime-wasi = { path = "vendor/wasmtime-wasi" }`, but the builder stage only copies `Cargo.toml` and `crates/` — `cargo build` inside the image would fail ("failed to load source ... vendor/wasmtime-wasi"). Add after `COPY crates ./crates`:

```dockerfile
COPY vendor ./vendor
```

- [ ] **Step 2: Verify the workspace still builds**

Run: `cargo check --workspace` (from repo root)
Expected: exit 0, no errors.

- [ ] **Step 3: Initialize git and review what would be committed**

```bash
cd /root/edgewasm-runtime
git init
git add -A
git status --short | head -40
```

Expected: `vendor/wasmtime-wasi/` and `Cargo.lock` are staged; `target/`, `*.wasm`, `*.ewrpc`, `.env` are NOT (existing `.gitignore` covers them).

- [ ] **Step 4: Commit the baseline**

```bash
git commit -m "$(cat <<'EOF'
chore: initialize repository with full EdgeWasm-Runtime implementation

Complete 6-step build: wasmtime sandbox, AOT cache, HTTP gateway, auth +
rate limiting, sample functions, docs. Includes vendored wasmtime-wasi
patch for multi-iovec fd_read/fd_write (upstream issue #8037 open).

Generated with Codebuff 🤖
Co-Authored-By: Codebuff <noreply@codebuff.com>
EOF
)"
```

- [ ] **Step 5: Verify**

Run: `git log --oneline | head -1` → one commit. `git status --short` → clean.

---

### Task 2: Vendored wasmtime-wasi cleanup + upstream verification

**Files:**
- Modify: `vendor/wasmtime-wasi/src/p1.rs` (dead-code removal)
- Modify: `vendor/wasmtime-wasi/PATCH.md` (upstream status note)

**Interfaces:**
- Consumes: Task 1's baseline.
- Produces: a warning-free vendored crate (`cargo clippy -p wasmtime-wasi` clean) with identical runtime behavior, verified by the multi-iovec regression tests.

- [ ] **Step 1: Inspect the dead-code sites and the patch diff**

Read `vendor/wasmtime-wasi/src/p1.rs` around lines 149-260 (the two `first_non_empty_ciovec` helpers) and around `fd_write_impl`/`fd_read` (the patched sections), plus `PATCH.md` to see exactly what the patch changed. Determine:
1. Is `first_non_empty_ciovec` (line 181) referenced anywhere? (`grep -n first_non_empty_ciovec vendor/wasmtime-wasi/src/p1.rs`)
2. Does the patched `fd_write_impl` still honor `FdWrite::At(offset)` for file writes, or did the patch drop the offset seek?

- [ ] **Step 2: Remove dead code without changing behavior**

If `first_non_empty_ciovec` is unreferenced, delete the method and its doc comment. For `FdWrite::At(u64)` (field never read): if the patch dropped the offset-seek for `File` writes, restore it inside the iovec loop (`write_at` semantics: seek to `offset`, write iovec, advance `offset` by bytes written) so the field is read and pwrite behavior is preserved. If files are truly out of scope (no preopens in this runtime), instead simplify the variant to `At(())` and document why in `PATCH.md`. Verify the multi-iovec regression tests still pass either way.

- [ ] **Step 3: Verify the vendored crate is warning-free**

Run: `cargo clippy -p wasmtime-wasi -- -D warnings`
Expected: no warnings. Then `cargo test -p edgewasm-runtime --test sandbox` → all pass (incl. the two multi-iovec tests).

- [ ] **Step 4: Verify upstream status and record it in PATCH.md**

Check `https://github.com/bytecodealliance/wasmtime/issues/8037` (still open as of 2026-08) and add a short "Upstream status" section to `PATCH.md` stating: issue #8037 remains open; the multi-iovec limitation exists in the 47.0.3 p1 adapter; the vendor patch is therefore still required; revisit on wasmtime upgrade.

- [ ] **Step 5: Commit**

```bash
git add vendor/
git commit -m "$(cat <<'EOF'
chore(vendor): remove dead code from wasmtime-wasi patch, record upstream status

Generated with Codebuff 🤖
Co-Authored-By: Codebuff <noreply@codebuff.com>
EOF
)"
```

---

### Task 3: Kubernetes deployment manifests

**Files:**
- Create: `deploy/k8s/namespace.yaml`, `deploy/k8s/configmap.yaml`, `deploy/k8s/secret.yaml`, `deploy/k8s/deployment.yaml`, `deploy/k8s/service.yaml`, `deploy/k8s/ingress.yaml`, `deploy/k8s/hpa.yaml`
- Modify: `docs/OPERATIONS.md` (Kubernetes section references `deploy/k8s/`)

**Interfaces:**
- Produces: apply-able manifests (`kubectl apply -k deploy/k8s/`-style, plain files), image `edgewasm-runtime:latest`, container port 8080, `/healthz` probes, Secret `edgewasm-api-keys` feeding `EDGEWASM_API_KEYS`, ConfigMap for tunables, Ingress TLS, HPA (CPU 70%, min 1, max 10).

- [ ] **Step 1: Write the manifests**

`namespace.yaml` — `edgewasm` namespace.
`configmap.yaml` — `EDGEWASM_LOG_FORMAT=json`, `EDGEWASM_MAX_CONCURRENT=64`, `EDGEWASM_MAX_MEMORY_BYTES=67108864`, `EDGEWASM_TIMEOUT_MS=500`.
`secret.yaml` — `EDGEWASM_API_KEYS` with a clearly-marked placeholder (`<base64 of your-admin-key,svc-a:invoke>`), type Opaque.
`deployment.yaml` — 1 replica (HPA scales), image `edgewasm-runtime:latest`, ports 8080, `envFrom` ConfigMap + Secret, liveness+readiness probes on `/healthz` (periodSeconds 10, failureThreshold 3), resources requests 50m/64Mi limits 500m/256Mi, `securityContext: {runAsNonRoot: true, allowPrivilegeEscalation: false}`, args `serve --modules-dir /wasm-modules --listen 0.0.0.0:8080`.
`service.yaml` — ClusterIP, port 8080 → 8080.
`ingress.yaml` — hosts `edgewasm.example.com`, paths `/api/v1` and `/metrics`, `secretName: edgewasm-tls`, class `nginx`.
`hpa.yaml` — `minReplicas: 1`, `maxReplicas: 10`, CPU 70%, target `Deployment/edgewasmd`.

- [ ] **Step 2: Validate YAML parses**

Run: `python3 -c "import yaml,glob; [yaml.safe_load(open(f)) for f in glob.glob('deploy/k8s/*.yaml')]; print('all yaml ok')"`
Expected: `all yaml ok` (re-run with `yaml.safe_load_all` for files with multiple documents).

- [ ] **Step 3: Update OPERATIONS.md**

Add a "Kubernetes (quick start)" subsection under the existing deployment section: `kubectl create namespace edgewasm`, `kubectl apply -f deploy/k8s/`, edit Secret before apply, Ingress TLS termination note (cert-manager), HPA note (metrics-server required), multi-replica note pointing at the Redis rate-limit task.

- [ ] **Step 4: Commit**

```bash
git add deploy/ docs/OPERATIONS.md
git commit -m "$(cat <<'EOF'
docs(deploy): add Kubernetes manifests (Secret, Ingress TLS, HPA)

Generated with Codebuff 🤖
Co-Authored-By: Codebuff <noreply@codebuff.com>
EOF
)"
```

---

### Task 4: Redis-backed distributed rate limiting

**Files:**
- Modify: `crates/edgewasm-gateway/Cargo.toml` (add `redis` dep), `crates/edgewasm-gateway/src/auth.rs`, `crates/edgewasm-gateway/src/handlers.rs`, `crates/edgewasm-gateway/src/server.rs`, `crates/edgewasm-gateway/src/metrics.rs`, `crates/edgewasm-cli/src/cli.rs`, `crates/edgewasm-cli/src/serve.rs`, `crates/edgewasm-gateway/tests/e2e.rs`
- Modify: `docs/OPERATIONS.md` (flag table + multi-replica note), `docs/ARCHITECTURE.md` (§11 auth)

**Interfaces:**
- Consumes: `AuthConfig` (existing `parse`, `authenticate`, `allow`), `GatewayConfig` fields, `ServeArgs`.
- Produces:
  - `pub enum RateLimitBackend { Local, Redis }` (with `FromStr`/`Display`)
  - `AuthConfig::parse_backend(keys: &str, rate_limit_rps: u64, backend: RateLimitBackend, redis_url: &str) -> Result<Self, ParseError>`
  - `impl AuthConfig { pub async fn allow(&self, principal: &Principal) -> Result<bool, RateLimitError> }` — `Ok(false)` = over budget (429), `Err` = backend unavailable (503).
  - `pub enum RateLimitError { BackendUnavailable }`
  - `GatewayConfig { .., rate_limit_backend: RateLimitBackend, redis_url: String }`
  - CLI: `--rate-limit-backend <local|redis>` (env `EDGEWASM_RATE_LIMIT_BACKEND`, default `local`), `--redis-url <url>` (env `EDGEWASM_REDIS_URL`, default `redis://127.0.0.1:6379`)
  - Metric `edgewasm_rate_limited_total` (counter, label `key_scope` = `authenticated`).

- [ ] **Step 1: Write failing unit tests for the Redis fixed-window logic (pure functions)**

In `auth.rs` tests, add tests for a new pure helper `fn redis_window_key(digest: [u8;32], now_secs: u64) -> String` (expected `ewr:rl:<hex>:<now_secs>`) and `fn redis_allow_script() -> redis::Script` (Lua: `local c = redis.call('INCR', KEYS[1]) if c == 1 then redis.call('EXPIRE', KEYS[1], 2) end return c`). Also a parse test: `AuthConfig::parse_backend("k", 5, RateLimitBackend::Redis, "redis://127.0.0.1:6379")` is `Ok` and `allow` on a `Local` config still behaves as before.

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test -p edgewasm-gateway --lib auth`
Expected: compile errors (helpers don't exist yet).

- [ ] **Step 3: Implement the backend abstraction**

In `auth.rs`:
- Add `use redis::aio::ConnectionManager;` and `use redis::AsyncCommands;`.
- `enum Limiter { Local(Mutex<FixedWindow>), Redis { conn: ConnectionManager, rps: u64 } }` — note `AuthConfig` derives `Clone`: `ConnectionManager` is `Clone`, so manual `Clone` impl maps it accordingly (keep the existing manual `Clone for AuthConfig`).
- `parse_backend`: build keys/roles like `parse` (extract shared private `fn parse_keys(keys: &str) -> Result<HashMap<[u8;32], KeyRole>, ParseError>`), then construct the limiter: `Local` → `FixedWindow::new(rps)`; `Redis` → connect `redis::Client::open(redis_url)?.get_connection_manager().await` and return a new `ParseError::RedisUnavailable(String)` variant on failure (add to `ParseError`, `Display`, tests).
- `async fn allow(&self, principal: &Principal) -> Result<bool, RateLimitError>`:
  - `Local`: `Ok(self.limiter.local().allow_at(digest, now_secs()))` (refactor: keep `FixedWindow::allow_at`).
  - `Redis`: run the Lua script with `KEY = redis_window_key(digest, now_secs())`, `ARGV = [rps]`; `Ok(count <= rps)`; map connection errors to `Err(RateLimitError::BackendUnavailable)`.
- Keep the old sync `allow(&self, principal) -> bool` REMOVED — update all call sites (only `handlers.rs::authorize`).

- [ ] **Step 4: Make `authorize` async and wire the 503 path**

In `handlers.rs`: `fn authorize` → `async fn authorize`. Replace `if !self.auth.allow(&principal)` with:

```rust
match self.auth.allow(&principal).await {
    Ok(true) => {}
    Ok(false) => return Err(Box::new(error_envelope(429, "rate_limited", "per-key request rate limit exceeded; retry later"))),
    Err(_) => return Err(Box::new(error_envelope(503, "rate_limiter_unavailable", "rate limiter backend unavailable; retry later"))),
}
```

In `dispatch`: `state.authorize(...)` → `state.authorize(...).await`.

- [ ] **Step 5: Wire config through server + CLI**

In `server.rs`: add `rate_limit_backend: RateLimitBackend` and `redis_url: String` to `GatewayConfig` (+ `Default`), pass to `AuthConfig::parse_backend(...)` in `build_state`.
In `cli.rs`: add the two `#[arg(long, env = ...)]` fields (see Interfaces).
In `serve.rs`: pass `args.rate_limit_backend` / `args.redis_url` into `GatewayConfig`.

- [ ] **Step 6: Add the metric**

In `metrics.rs`: add `pub rate_limited: IntCounterVec` (label `key_scope`) or a plain `IntCounter`, register it, expose a setter; in `handlers.rs` record it on the 429 path (label `authenticated`).

- [ ] **Step 7: e2e test for the local path regression + gated Redis test**

In `tests/e2e.rs`: existing rate-limit e2e tests keep passing with the now-async path. Add a new test `rate_limit_backend_redis_requires_url` that asserts `AuthConfig::parse_backend("k", 2, RateLimitBackend::Redis, "redis://127.0.0.1:1")` fails with `RedisUnavailable` (unreachable port — fail fast at startup, no server needed). Optionally an env-gated live test (`EDGEWASM_TEST_REDIS_URL`) that is skipped when unset (mirror the `EDGEWASM_MODULES_DIR` gating pattern).

- [ ] **Step 8: Verification gate**

Run: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all -- --check`. All green.

- [ ] **Step 9: Update docs**

OPERATIONS.md flag table: `--rate-limit-backend` / `EDGEWASM_RATE_LIMIT_BACKEND` / `local`; `--redis-url` / `EDGEWASM_REDIS_URL` / `redis://127.0.0.1:6379`; add a "Distributed rate limiting" subsection (fixed window via Redis INCR+EXPIRE, Lua atomicity, fail-closed 503 on backend outage, multi-replica note now resolved). ARCHITECTURE.md §11: note the async backend and 503 `rate_limiter_unavailable` code. Add `rate_limited_total` to the metrics dictionary in OPERATIONS.

- [ ] **Step 10: Live smoke test with a real local Redis (if available) or documented skip**

Try `redis-cli ping` / `redis-server --version`; if a Redis binary is present, start it on 127.0.0.1:6379, run `edgewasmd serve --api-keys admin --rate-limit-rps 2 --rate-limit-backend redis` and curl 3 invokes → expect 200, 200, 429. If Redis is absent, note it and rely on the fail-fast startup test. Either way, record the outcome in the commit message body.

- [ ] **Step 11: Commit**

```bash
git add crates/ docs/
git commit -m "$(cat <<'EOF'
feat(gateway): Redis-backed distributed rate limiting

Adds a local|redis backend behind an async allow() with fixed-window
INCR+EXPIRE (Lua) semantics, fail-closed 503 on backend outage, new
--rate-limit-backend/--redis-url flags, and rate_limited_total metric.
Local default keeps single-node behavior unchanged.

Generated with Codebuff 🤖
Co-Authored-By: Codebuff <noreply@codebuff.com>
EOF
)"
```

---

### Task 5: wasmtime upgrade evaluation (keep or drop the vendor patch)

**Files:**
- Modify: `Cargo.toml` (wasmtime/wasmtime-wasi pins — only if upgraded), `vendor/wasmtime-wasi/PATCH.md`, `docs/OPERATIONS.md` (vendored-dependency note), `docs/ARCHITECTURE.md` (§6 patch note)

**Interfaces:**
- Consumes: Task 1-4 baseline.
- Produces: an evidence-based decision, documented, with the full verification gate green. Either (a) upgraded to the latest wasmtime whose p1 adapter fixes multi-iovec → delete `vendor/` and the `[patch.crates-io]` block; or (b) stayed on 47.0.3 with the vendor patch → PATCH.md + docs updated with the finding.

- [ ] **Step 1: Determine the latest wasmtime/wasmtime-wasi versions**

Run: `cargo search wasmtime --limit 3` and `cargo search wasmtime-wasi --limit 3`. Cross-check crates.io via web (`https://crates.io/crates/wasmtime`).

- [ ] **Step 2: Check whether the multi-iovec p1 bug is fixed upstream**

Search the wasmtime changelog/releases for the p1 adapter iovec fix (issue #8037; search "first_non_empty_ciovec" or "iovec" in the wasmtime-wasi history). The issue was still OPEN as of 2026-08-13.

- [ ] **Step 3a: If a newer version exists and fixes the bug**

Bump `wasmtime`/`wasmtime-wasi` to the latest in `Cargo.toml` (keep the `[patch.crates-io]` temporarily so the build resolves), then try removing the patch + `vendor/`. Run the full verification gate, especially `sandbox.rs::multi_iovec_*` and `cmodule.rs` tests. If MSRV/API churn breaks the workspace beyond reasonable effort, abort back to 47.0.3 (git revert) and document.

- [ ] **Step 3b: If the bug is still unfixed upstream**

Do not upgrade. Update `PATCH.md` and `docs/OPERATIONS.md`/`ARCHITECTURE.md` notes with: latest checked version, date, issue still open, vendor patch remains required, and the re-evaluation trigger (wasmtime release that lands the fix).

- [ ] **Step 4: Verification gate**

Run: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all -- --check`. All green.

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml Cargo.lock vendor/ docs/   # as applicable
git commit -m "$(cat <<'EOF'
chore(deps): wasmtime upgrade evaluation — <decision>

<2-3 sentences: version checked, whether the multi-iovec fix landed
upstream, what changed or why the vendor patch stays.>

Generated with Codebuff 🤖
Co-Authored-By: Codebuff <noreply@codebuff.com>
EOF
)"
```

---

## Self-Review

- **Spec coverage:** All five approved items map 1:1 to Tasks 1-5. Dockerfile vendor bug (discovered during context gathering) folded into Task 1.
- **Placeholder scan:** All code blocks are concrete; no TBDs. Task 5's steps 3a/3b are decision branches with explicit criteria, not placeholders.
- **Type consistency:** `parse_backend`, `async fn allow`, `RateLimitBackend`, `RateLimitError`, `RedisUnavailable` are defined in Task 4 and referenced consistently across auth.rs/handlers.rs/server.rs/cli.rs/serve.rs.
