# Operating EdgeWasm-Runtime

Deployment, configuration, tuning, observability, and security for people
running `edgewasmd` in production.

## Deployment

The daemon is a single static binary. No runtime, no interpreter, no sidecar
process per function. Everything it needs at boot is one binary plus a
directory of `.wasm` files.

### Bare binary

```sh
make build                     # host triple, release
install -m 0755 target/release/edgewasmd /usr/local/bin/
mkdir -p /var/lib/edgewasm/functions
edgewasmd serve \
  --modules-dir /var/lib/edgewasm/functions \
  --listen 0.0.0.0:8080 \
  --log-format json
```

### systemd

```ini
# /etc/systemd/system/edgewasmd.service
[Unit]
Description=EdgeWasm-Runtime gateway
After=network-online.target

[Service]
ExecStart=/usr/local/bin/edgewasmd serve \
    --modules-dir /var/lib/edgewasm/functions \
    --listen 0.0.0.0:8080 \
    --log-format json
Restart=on-failure
RestartSec=2
Environment=EDGEWASM_MAX_CONCURRENT=128

[Install]
WantedBy=multi-user.target
```

The daemon exits cleanly on `SIGTERM`: the accept loop stops, in-flight
invocations finish, then the process exits. systemd's default stop timeout
works; no special handling needed.

### Container

```sh
make docker                     # multi-stage, distroless, non-root
make docker-run                 # local smoke: -p 8080:8080
```

Mount the functions directory and the AOT cache as volumes so both survive
restarts:

```sh
docker run -d --name edgewasm \
  -p 8080:8080 \
  -v /var/lib/edgewasm/functions:/functions \
  -v /var/lib/edgewasm/aot:/functions/.aot \
  edgewasm-runtime:latest serve --modules-dir /functions
```

### Cross-compilation

```sh
make build-x86_64   # x86_64-unknown-linux-musl, static (needs cross + Docker)
make build-aarch64  # aarch64-unknown-linux-musl, static
make build-linux-native  # aarch64 on an aarch64 host, no Docker
```

`cross` builds land in `target/<triple>/release/edgewasmd`. The musl targets
produce fully static binaries that run on any matching Linux without libc
dependencies.

### Kubernetes (quick start)

Ready-made manifests live in `deploy/k8s/` (Namespace, ConfigMap, Secret,
Deployment, Service, Ingress with TLS, HPA). From a checkout:

```bash
# 1. edit deploy/k8s/secret.yaml: put real API keys in EDGEWASM_API_KEYS
#    (or create the secret imperatively, see the file header)
# 2. provision a TLS cert for the Ingress host (e.g. cert-manager) into the
#    `edgewasm-tls` secret, and set your real host in ingress.yaml
kubectl apply -f deploy/k8s/
kubectl -n edgewasm rollout status deploy/edgewasmd
```

Operational notes:

- The image (`edgewasm-runtime:latest`) is built by `make docker`; the
  container bundles `wasm-modules/` and runs `edgewasmd serve`. Deployed
  functions (uploaded via the API) land in the container's writable layer and
  are lost on restart, so for production:
- Put the functions directory (and `.aot`) on a `PersistentVolume` so the
  AOT artifact cache survives pod restarts. Otherwise every restart pays the
  compile cost again and the LRU starts cold.
- Point the `HorizontalPodAutoscaler` at CPU (the shipped `deploy/k8s/hpa.yaml`
  uses CPU; needs only metrics-server, nothing edgewasm-specific). Custom
  metrics (`edgewasm_active_sandboxes` / `edgewasm_http_requests_total`)
  work too, but need a Prometheus + adapter setup that scrapes the
  **authenticated** `/metrics` endpoint (see Observability) — only worth it
  if you already run that stack.
- TLS terminates at the ingress; the daemon itself serves plain HTTP
  (see Security).
- With more than one replica, the in-process rate limiter is per-pod: apply
  `deploy/k8s/redis.yaml` (bundled Redis, no persistence needed — rate-limit
  keys auto-expire) and switch `--rate-limit-backend` to `redis` (see
  ConfigMap comments). Apply Redis **before** flipping the backend: the
  daemon fails fast at startup when Redis is unreachable.

## Configuration reference

Every flag has an `EDGEWASM_*` environment variable and a default. The env
variable wins over the flag default; an explicit flag wins over the env
variable.

### `serve`

| Flag | Env | Default | Meaning |
|------|-----|---------|---------|
| `--listen` | `EDGEWASM_LISTEN` | `0.0.0.0:8080` | Bind address |
| `--modules-dir` | `EDGEWASM_MODULES_DIR` | `wasm-modules` | Directory scanned for `*.wasm` |
| `--aot-dir` | `EDGEWASM_AOT_DIR` | `<modules-dir>/.aot` | On-disk AOT artifact cache |
| `--max-memory-bytes` | `EDGEWASM_MAX_MEMORY_BYTES` | `67108864` (64 MiB) | Per-invocation memory cap |
| `--timeout-ms` | `EDGEWASM_TIMEOUT_MS` | `500` | Per-invocation execution budget |
| `--max-concurrent` | `EDGEWASM_MAX_CONCURRENT` | `64` | In-flight invocation cap; excess gets HTTP 503 |
| `--max-body-bytes` | `EDGEWASM_MAX_BODY_BYTES` | `4194304` (4 MiB) | Accepted request/upload body cap |
| `--refresh-ms` | `EDGEWASM_REFRESH_MS` | `5000` | Hot-reload scan interval |
| `--api-keys` | `EDGEWASM_API_KEYS` | unset | Comma-separated `key[:role]` list; role `admin` (default) or `invoke`. Unset = auth disabled (dev mode, warned at startup) |
| `--rate-limit-rps` | `EDGEWASM_RATE_LIMIT_RPS` | `0` | Per-key fixed-window rate limit, requests/second (0 = disabled; needs keys) |
| `--rate-limit-backend` | `EDGEWASM_RATE_LIMIT_BACKEND` | `local` | `local` (in-process) or `redis` (shared across replicas) |
| `--redis-url` | `EDGEWASM_REDIS_URL` | `redis://127.0.0.1:6379` | Redis URL for the `redis` rate-limit backend (fail-fast at startup) |
| `--log-format` | `EDGEWASM_LOG_FORMAT` | `text` | `text` or `json` |

### `compile` and `list`

- `edgewasmd compile --module foo.wasm [--out foo.ewrpc]`: AOT-precompile a
  module into a native artifact (the same artifact the runtime produces on
  upload, usable for warming caches ahead of a deploy).
- `edgewasmd list --modules-dir DIR`: print the functions the server would
  discover, without running it.

### Distributed rate limiting (Redis)

The `local` backend (default) keeps per-key budgets in the daemon's memory:
correct for a single node, but each replica counts its own requests. For
multi-replica deployments set `--rate-limit-backend redis` (or
`EDGEWASM_RATE_LIMIT_BACKEND=redis`) with `--redis-url`; budgets then live
in Redis and are shared cluster-wide.

- **Algorithm:** fixed window (one wall-clock second) per key, implemented
  as one atomic Lua script — `INCR` the per-key-per-window counter, set
  `EXPIRE` on first hit, and compare the count against `--rate-limit-rps`.
  A single round trip, so concurrent replicas cannot race.
- **Fail-closed:** if Redis is unreachable at startup, the daemon refuses to
  start (`rate limiter backend unavailable`). If Redis dies *after* startup,
  requests answer `503 rate_limiter_unavailable` instead of letting
  unbounded traffic through. This is deliberate: rate limiting is a safety
  control, and failing open would defeat it.
- **Ops:** point `--redis-url` at a managed Redis or a small dedicated
  instance. Keys are namespaced (`ewr:rl:<digest>:<window>`), auto-expire
  after 2 seconds, and need no cleanup.

## Tuning

Start from the defaults; they are sane for a single small node. Change one
knob at a time and watch `/metrics`.

| Goal | Knob | Direction |
|------|------|-----------|
| Higher throughput | `--max-concurrent` | Raise it, but watch `edgewasm_active_sandboxes` and tail latency. Past the saturation point, p95 degrades and 503s appear. |
| Tighter memory envelope | `--max-memory-bytes` | Lower to 16–32 MiB if your functions are small. Traps become 500s, so verify every function first. |
| Longer-running functions | `--timeout-ms` | Raise for CPU-heavy workloads. The epoch watchdog keeps them bounded either way. |
| Bigger request bodies | `--max-body-bytes` | The body is read before the concurrency slot is taken, so big bodies cost memory, not sandbox slots. |
| Faster hot-reload | `--refresh-ms` | Lower to 1000 for dev. Every scan stats the directory; keep it above ~500 ms in prod. |
| Cache pressure | LRU (64 MiB / 256 entries) | Not exposed as flags; raise the constants in `GatewayConfig` and rebuild if you host many large modules. |

The epoch tick (`epoch_ms`, default 10 ms) and output cap (1 MiB) are compile-
time defaults in `RuntimeLimits`. You rarely need to change them: 10 ms epoch
granularity means the watchdog lands within ~10 ms of the 500 ms budget.

## Observability

### Metrics (`GET /metrics`, Prometheus text format)

**Access control:** when `--api-keys` is set, `/metrics` requires an
**admin** key — it is not public like `/healthz`. Prometheus must send
`X-API-Key: <admin-key>` on every scrape (the gateway reads only that
header, not `Authorization`), and the key should be a dedicated scrape
credential — an `admin` key; `invoke` keys get 403. Prometheus 2.26+
scrape config (the `headers` option sets `X-API-Key` directly):

```yaml
scrape_configs:
  - job_name: edgewasm
    metrics_path: /metrics
    static_configs:
      - targets: ["edgewasm.example.com"]
    headers:
      X-API-Key: <admin-key>
```

| Metric | Type | Labels | What it tells you |
|--------|------|--------|-------------------|
| `edgewasm_http_requests_total` | counter | `route`, `status` | Gateway traffic, error rates per route |
| `edgewasm_invocations_total` | counter | `function`, `status` | Sandbox executions and their outcomes |
| `edgewasm_cold_start_duration_ns` | histogram | `function` | Instantiation cost on cache misses |
| `edgewasm_execution_duration_ms` | histogram | `function` | Pure sandboxed execution time |
| `edgewasm_active_sandboxes` | gauge | — | Current in-flight invocations; the saturation signal |
| `edgewasm_memory_usage_bytes` | gauge | `function` | Peak linear memory of the last invocation per function |
| `edgewasm_cache_hits_total` / `edgewasm_cache_misses_total` | counter | — | LRU + AOT effectiveness; hit ratio = 1 − misses/hits |
| `edgewasm_rate_limited_total` | counter | — | Requests rejected by the per-key rate limiter (429s) |

Alert-worthy signals: `edgewasm_active_sandboxes` pinned at
`--max-concurrent` (you are saturated, 503s incoming), 504 spikes per
function (a function hangs, the epoch watchdog is doing its job), a
cache hit ratio dropping (hot-reload churn or LRU thrash), and
`edgewasm_rate_limited_total` climbing (bad clients or an undersized
`--rate-limit-rps`).

### Logs

`--log-format json` emits structured lines with `timestamp`, `level`,
`target`, and fields. The invocation path logs `func_id`, `cold` (bool),
`duration_ms`, and `status` on every request. Scrape them into your log
pipeline and group by `func_id` for per-function latency and error tracking.

### Error envelopes

Every non-2xx response is JSON:

```json
{"error": {"code": "deadline_exceeded", "message": "execution exceeded the 500ms budget"}}
```

Codes you will see: `not_found`, `invalid_func_id`, `payload_too_large`,
`sandboxes_busy`, `memory_limit_exceeded`, `deadline_exceeded`,
`output_limit_exceeded`, `module_invalid`, `internal`, and — with
`--api-keys` set — `unauthorized` (401, missing/invalid key),
`forbidden` (403, key lacks the required role), `rate_limited` (429,
per-key budget exhausted), and `rate_limiter_unavailable` (503, the Redis
backend is down — fail-closed). Alert on `sandboxes_busy` and the 5xx
codes; `unauthorized`/`forbidden`/`rate_limited` spikes mean bad clients
or a misconfigured key.

## Health checks

- `GET /healthz` returns 200 once the engine, registry, and metrics are up.
  Use it for load-balancer and kube probes (liveness and readiness both
  work; there is no warm-up period beyond the first scan).

## Security

The threat model: the gateway serves untrusted WASM to the public internet.
The defense is layered.

> **Vendored dependency note:** `wasmtime-wasi` 47.0.3 is vendored with a
> one-function patch (see `vendor/wasmtime-wasi/PATCH.md`) so multi-iovec
> `fd_read`/`fd_write` are honored in order (upstream truncates to the first
> iovec). Function output is therefore never silently cut off. Revisit the
> vendor directory on any wasmtime upgrade; the `multi_iovec_*` regression
> tests in `crates/edgewasm-runtime/tests/sandbox.rs` guard it. **As of
> 2026-08-13, 47.0.3 is the latest published wasmtime/wasmtime-wasi release
> and upstream issue #8037 remains open, so there is no newer version that
> drops the patch — re-evaluate when either changes.**

1. **The engine sandbox is the real boundary.** wasmtime gives each
   invocation an isolated linear memory, no host imports beyond the WASI
   pipes the gateway installs, and hard caps on memory, tables, instances,
   and stack. `infinite-loop` and `memory-bomb` in the sample set exist to
   prove the caps fire.
2. **Deterministic execution bounds.** The epoch watchdog kills hung
   functions within ~10 ms of their budget. A function cannot spin forever
   and cannot grow past its cap.
3. **Resource isolation at the gateway.** `--max-concurrent` bounds the
   number of live sandboxes; excess traffic gets an immediate 503 instead of
   queueing. Request bodies are read and capped before a concurrency slot is
   taken, so slow clients cannot hold sandboxes hostage.
4. **API-key authentication and per-key rate limits.** Set
   `EDGEWASM_API_KEYS` to a comma-separated `key[:role]` list (`admin` keys
   manage and invoke; `invoke` keys only invoke; bare keys are `admin`).
   Requests must then carry `X-API-Key`; missing/invalid keys get 401,
   role violations get 403, and `--rate-limit-rps` caps each key to a
   fixed one-second window (429 beyond it). Only SHA-256 digests of keys
   are stored, so the key material never lives in memory or logs.
   `/healthz` stays public for orchestrator probes. Unset keys = open dev
   mode, with a startup warning.
5. **The host is hardened by construction.** `unsafe` is hard-forbidden
   workspace-wide except one audited AOT-deserialization site. The daemon
   runs as a single process; see [ARCHITECTURE.md §12](ARCHITECTURE.md) for
   the full model.

What the sandbox does not give you, and you must add at the edge:

- **TLS.** Terminate it in front (LB, ingress, or your proxy). The daemon
  speaks plain HTTP.
- **Authentication and quotas.** There is no built-in authN or per-tenant
  rate limiting. Put an authenticating proxy in front, or you are running an
  open invoke-anything endpoint.
- **Secrets.** Modules read environment variables the gateway sets from the
  request. Nothing else. Do not put host secrets in the process environment
  of the daemon.
- **Network egress.** WASI modules get no sockets in this configuration.
  If you later enable WASI networking, that is a new trust boundary; review
  it as such.

## Day-2 recipes

**Rolling upgrade with warm caches.** Pre-compile new modules, then swap
files atomically:

```sh
edgewasmd compile --module new-echo.wasm --out /tmp/new-echo.ewrpc
mv new-echo.wasm /var/lib/edgewasm/functions/echo.wasm   # atomic rename
# the scanner hot-reloads; the AOT artifact is reused on the first invoke
```

**Backup.** The only state worth backing up is the functions directory and
`.aot` (a cache; regenerable). The daemon itself is stateless.

**Recovering a poisoned node.** Delete the `.aot` directory and restart. The
LRU rebuilds on demand; the disk cache was an optimization, not a source of
truth. Corrupt artifacts are detected by fingerprint and removed on load.

**Capacity planning.** Run the bench harness on the target hardware first
([BENCHMARKS.md](BENCHMARKS.md)), then size `--max-concurrent` from
`edgewasm_active_sandboxes` under load. A single modern core sustains
hundreds of invocations per second for echo-sized functions; the ceiling
moves with your function's real work.
