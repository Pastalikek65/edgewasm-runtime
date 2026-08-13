# Writing functions for EdgeWasm-Runtime

A function is a WASI preview 1 `command` module: a `wasm32-wasip1` binary
that reads the request on **stdin**, writes the response on **stdout**, and
exits. No SDK, no framework, no runtime glue. If it runs as a WASI command,
it runs here.

## The function contract

The gateway binds each request like this:

| Request part | Where it goes | How you read it |
|--------------|---------------|-----------------|
| Body | `stdin` pipe | `read` from stdin |
| Response | `stdout` pipe | `write` to stdout, then exit 0 |
| Method | env `EDGEWASM_METHOD` | `std::env::var` |
| Path | env `EDGEWASM_PATH` | `std::env::var` |
| Query string | env `EDGEWASM_QUERY` (absent if empty) | `std::env::var` |
| Function id | env `EDGEWASM_FUNC_ID` | `std::env::var` |
| Runtime version | env `EDGEWASM_VERSION` | `std::env::var` |
| Each request header | env `HTTP_<UPPER_SNAKE>` | `X-Custom-Token` becomes `HTTP_X_CUSTOM_TOKEN` |
| Diagnostics | `stderr` | captured, logged server-side, never in the response body |

### Exit codes map to HTTP status

| Function exit | HTTP response |
|---------------|---------------|
| 0, non-empty stdout | 200, body = stdout bytes |
| 0, empty stdout | 204, no body |
| non-zero | 502, stderr snippet in the error envelope |

The invoke response sets no `content-type` header: the body is exactly
what your function wrote to stdout. If you want JSON back, write JSON to
stdout, and set your own `content-type` expectation on the client (or have
the function emit it as the first line of the body if your clients need
it). Only the error envelopes and `/metrics` carry a content type.

### Sandbox boundaries

Violating any of these kills the invocation deterministically:

| Limit | Default | On violation |
|-------|---------|--------------|
| Linear memory | 64 MiB | 500, `memory_limit_exceeded` |
| Wall-clock budget | 500 ms (epoch watchdog) | 504, `deadline_exceeded` |
| Captured stdout/stderr | 1 MiB each | output truncated, invocation killed |
| Wasm stack | 512 KiB | trap |

All of these are configurable per deployment (see
[OPERATIONS.md](OPERATIONS.md)). Write functions that stay under them and you
never see the failure paths.

## Rust

Target `wasm32-wasip1` with a plain **binary** crate. Use a bin crate, not a
cdylib: a cdylib emits the reactor ABI without `_start`, and the runtime
invokes the `command` ABI.

`Cargo.toml`:

```toml
[package]
name = "my-function"
version = "0.1.0"
edition = "2021"

[dependencies]
serde_json = { version = "1", default-features = false }  # if you need JSON
```

Put your code in `src/main.rs` (a bin crate). Do not add a `[lib]` section:
a cdylib produces the reactor ABI, which this runtime does not invoke.

Build:

```sh
rustup target add wasm32-wasip1
cargo build --target wasm32-wasip1 --release
# artifacts/my-function.wasm
```

### Echo function

```rust
use std::io::{Read, Write};

fn main() {
    let mut body = String::new();
    std::io::stdin()
        .read_to_string(&mut body)
        .expect("read request body from stdin");

    // metadata arrives via env, the body via stdin
    let response = serde_json::json!({
        "method": std::env::var("EDGEWASM_METHOD").unwrap_or_default(),
        "path": std::env::var("EDGEWASM_PATH").unwrap_or_default(),
        "query": std::env::var("EDGEWASM_QUERY").ok(),
        "content_type": std::env::var("HTTP_CONTENT_TYPE").ok(),
        "body": body,
    });

    std::io::stdout()
        .write_all(response.to_string().as_bytes())
        .expect("write stdout");
    // exit 0 → HTTP 200 with `response` as the body
}
```

### JSON processor

```rust
use serde_json::{json, Value};
use std::io::{Read, Write};

fn main() {
    let mut body = Vec::new();
    std::io::stdin().read_to_end(&mut body).expect("read stdin");

    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            // non-zero exit → HTTP 502; the message lands in the server log
            eprintln!("invalid json: {e}");
            std::process::exit(1);
        }
    };
    let values: Vec<f64> = parsed["values"]
        .as_array()
        .map(|arr| arr.iter().filter_map(|v| v.as_f64()).collect())
        .unwrap_or_default();

    let stats = json!({
        "count": values.len(),
        "sum": values.iter().sum::<f64>(),
        "mean": values.iter().sum::<f64>() / values.len().max(1) as f64,
        "min": values.iter().cloned().fold(f64::INFINITY, f64::min),
        "max": values.iter().cloned().fold(f64::NEG_INFINITY, f64::max),
    });
    std::io::stdout().write_all(stats.to_string().as_bytes()).expect("write stdout");
}
```

### Compile small

```toml
[profile.release]
opt-level = "z"     # size over speed: smaller modules, faster AOT compile
lto = true
codegen-units = 1
strip = true
```

## C (wasi-sdk)

Install [wasi-sdk](https://github.com/WebAssembly/wasi-sdk/releases) and add
its `bin` to your path. `clang` from a stock toolchain targets wasm too, but
without the WASI sysroot you lose libc (no `printf`, no `malloc`). wasi-sdk
gives you the full C standard library.

```sh
# with wasi-sdk on PATH
wasi-clang -O2 -o my-function.wasm my-function.c
# or
clang --target=wasm32-wasi --sysroot=$WASI_SDK/share/wasi-sysroot \
      -O2 -o my-function.wasm my-function.c
```

The runtime invokes the `command` ABI, so your program needs `_start`. With
wasi-sdk, a plain `main` gets it for free. Freestanding (no libc) also works:
define `_start` yourself and link with `-nostdlib`.

A shipped freestanding reference is `examples/functions/c-echo` (read stdin
via `fd_read`, write `c-echo:<body>` back via a two-iovec `fd_write`);
`make build-functions` builds it with a stock `clang` when present, and the
e2e suite verifies it. Full POSIX `readv`/`writev` semantics are supported:
multi-iovec reads and writes are honored in order (the runtime vendors
`wasmtime-wasi` with a one-function fix for this — see
`vendor/wasmtime-wasi/PATCH.md`).

```c
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* request body is on stdin; response goes to stdout; exit 0 means success */
int main(void) {
    char buf[4096];
    size_t n = fread(buf, 1, sizeof(buf), stdin);

    const char *method = getenv("EDGEWASM_METHOD");
    printf("{\"method\":\"%s\",\"body_bytes\":%zu}\n",
           method ? method : "", n);
    return 0;
}
```

For JSON in C, either hand-roll the output (as above) or vendor a header-only
parser such as [jsmn](https://github.com/zserge/jsmn). Keep dependencies out
of the module: every byte of the wasm ships to every node.

## Deploying

```sh
# deploy (the id is the path segment; it must match [A-Za-z0-9._-]{1,128})
curl -s -X PUT --data-binary @my-function.wasm \
     http://localhost:8080/api/v1/functions/my-function

# invoke
curl -s -X POST http://localhost:8080/api/v1/functions/my-function \
     -H 'content-type: application/json' -d '{"hello":"wasm"}'

# undeploy (drops the cache entry and the AOT artifact too)
curl -s -X DELETE http://localhost:8080/api/v1/functions/my-function

# list
curl -s http://localhost:8080/api/v1/functions
```

When the gateway runs with authentication enabled
(`EDGEWASM_API_KEYS="admin-key,svc:invoke"`), add the key to every request
(except `/healthz`):

```sh
curl -s -X POST http://localhost:8080/api/v1/functions/my-function \
     -H "X-API-Key: svc" -H 'content-type: application/json' \
     -d '{"hello":"wasm"}'
```

`admin`-role keys may invoke **and** deploy/undeploy/list; `invoke`-role
keys may only invoke (deploying with one returns `403 forbidden`). A
per-key rate limit (`--rate-limit-rps`) returns `429 rate_limited` when a
key exceeds its budget.

`PUT` compiles the module ahead of time (Cranelift to native code) and writes
the artifact to the AOT cache, so the first invocation after a deploy is
already warm. The server also scans the modules directory and hot-reloads
any file whose content changed, so `scp` a new `.wasm` over the old one and
the next invocation runs the new code. Replace files atomically
(`mv`/`rename`, not in-place writes) so the scanner never sees a half-written
module.

## Best practices

- **Read all of stdin before writing.** The body may arrive in multiple
  reads. Loop until EOF.
- **Keep stdout small.** The output cap is 1 MiB. Stream nothing; write the
  final payload once.
- **Bound memory.** A 64 MiB cap is generous for a request handler. If you
  allocate unboundedly, you will hit it, on purpose, by an attacker.
- **No threads, no sockets, no files.** WASI gives the runtime control over
  everything a module can touch. `std::net` and `std::fs` are either
  unavailable or scoped to the sandbox. Compute and I/O through stdin/stdout
  is the supported shape.
- **Exit non-zero on bad input.** The gateway turns that into a 502 with your
  stderr in the log. Do not fake a 200 with an error payload unless your
  client expects it.
- **Do not sleep.** The 500 ms epoch watchdog treats long sleeps as hangs.
- **Keep it stateless.** Instances are created per invocation; anything you
  keep in memory does not survive the request.

## Reference: the full sample set

The `examples/functions/` directory ships four worked functions that double
as integration tests:

- `echo`: request metadata + body round trip (data-binding proof)
- `json-processor`: serde_json statistics; invalid input exits 1 → 502
- `infinite-loop`: proves the epoch watchdog (504 in under 600 ms)
- `memory-bomb`: grows memory in 8 MiB chunks until the cap traps (500)

Build them all with `make build-functions` and read their sources as the
starting point for your own.
