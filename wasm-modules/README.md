# wasm-modules/

Runtime directory scanned by `edgewasmd serve` for function deployments.

Every `*.wasm` file here is registered under `<filename-without-ext>` as a
function id, e.g. `wasm-modules/json-processor.wasm` → `/api/v1/functions/json-processor`.

Built artifacts are **gitignored** — produce them with:

```sh
make build-functions          # builds examples/functions/* for wasm32-wasip1
make run                      # starts the gateway against this directory
```

Alternatively deploy any wasm32-wasip1 module you compiled yourself.
