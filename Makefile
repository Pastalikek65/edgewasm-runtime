# ============================================================================
# EdgeWasm-Runtime Makefile
#
# Targets:
#   make help                 show this help
#   make build                release build (host triple)
#   make dev                  debug build
#   make check                cargo check (all targets)
#   make test                 full test suite (unit + integration; e2e part lands in STEP 5)
#   make test-unit            workspace unit tests only
#   make lint                 clippy with -D warnings
#   make fmt / fmt-check      rustfmt
#   make build-functions      compile example functions -> wasm-modules/
#   make run                  run the gateway against wasm-modules/ (STEP 4)
#   make aot                  AOT-precompile a module (STEP 3)
#   make build-x86_64         cross-compile static x86_64-unknown-linux-musl (via cross)
#   make build-aarch64        cross-compile static aarch64-unknown-linux-musl (via cross)
#   make build-linux-native   build for aarch64-unknown-linux-gnu (no docker needed)
#   make docker / docker-run  container image / run it
#   make bench                benchmark harness (STEP 5/6)
#   make clean
# ============================================================================

SHELL      := /bin/bash
CARGO      ?= cargo
CROSS      ?= cross
MODULES    ?= wasm-modules
FUNCTIONS  := json-processor echo infinite-loop memory-bomb
# Freestanding C example functions (built with clang when present; no
# wasi-sdk needed — see examples/functions/c-echo/src/main.c).
C_FUNCTIONS := c-echo
CLANG      ?= clang
JOBS       ?= 4

# Keep linker RAM bounded on constrained machines (aarch64 CI/containers).
export CARGO_BUILD_JOBS ?= $(JOBS)

.PHONY: help all build dev check test test-unit lint fmt fmt-check \
        build-functions run aot build-x86_64 build-aarch64 build-linux-native \
        docker docker-run bench clean

help: ## Show this help
	@grep -E '^[a-zA-Z_-]+:.*?## .*$$' $(MAKEFILE_LIST) | \
		awk 'BEGIN {FS = ":.*?## "}; {printf "  \033[36m%-20s\033[0m %s\n", $$1, $$2}'

all: build

# ---------------------------------------------------------------------------
# Build
# ---------------------------------------------------------------------------
build: ## Release build (host triple)
	$(CARGO) build --release --workspace

dev: ## Debug build
	$(CARGO) build --workspace

check: ## Type-check everything without producing artifacts
	$(CARGO) check --workspace --all-targets

# ---------------------------------------------------------------------------
# Test / lint / fmt
# ---------------------------------------------------------------------------
test: build-functions ## Full test suite (unit + e2e integration)
	$(CARGO) test --workspace --all-targets
	EDGEWASM_MODULES_DIR=$(abspath $(MODULES)) $(CARGO) test -p edgewasm-gateway --test e2e -- --test-threads=1

test-unit: ## Workspace unit tests only (no wasm toolchain needed)
	$(CARGO) test --workspace --lib --bins

lint: ## Clippy, warnings are errors
	$(CARGO) clippy --workspace --all-targets -- -D warnings

fmt: ## Apply rustfmt
	$(CARGO) fmt --all

fmt-check: ## Verify formatting
	$(CARGO) fmt --all -- --check

# ---------------------------------------------------------------------------
# Example user functions (wasm32-wasip1)
# ---------------------------------------------------------------------------
build-functions: ## Compile example functions and copy them into $(MODULES)/
	@mkdir -p $(MODULES)
	@for f in $(FUNCTIONS); do \
		echo "==> building example function: $$f"; \
		$(CARGO) build --release --target wasm32-wasip1 --manifest-path examples/functions/$$f/Cargo.toml; \
		cp examples/functions/$$f/target/wasm32-wasip1/release/$$f.wasm $(MODULES)/$$f.wasm; \
	done
	@if command -v $(CLANG) >/dev/null 2>&1; then \
		for f in $(C_FUNCTIONS); do \
			echo "==> building C example function: $$f"; \
			$(CLANG) --target=wasm32 -O2 -nostdlib -Wl,--no-entry \
				examples/functions/$$f/src/main.c -o $(MODULES)/$$f.wasm; \
		done; \
	else \
		echo "==> $(CLANG) not found; skipping C example functions"; \
	fi
	@ls -lh $(MODULES)/*.wasm

run: ## Build examples and run the gateway (STEP 4 once implemented)
	$(MAKE) build-functions
	$(CARGO) run -p edgewasm-cli -- serve --modules-dir $(MODULES) --listen 0.0.0.0:8080

aot: ## AOT-precompile a wasm module into a cached artifact: make aot MODULE=foo.wasm
	$(CARGO) run -p edgewasm-cli -- compile --module $(MODULE) --out $(MODULE).ewrpc

# ---------------------------------------------------------------------------
# Cross-compilation (Linux ARM64 / AMD64)
# ---------------------------------------------------------------------------
# Static musl binaries via cross-rs (requires Docker):
#   cargo install cross
build-x86_64: ## Static x86_64-unknown-linux-musl (cross + docker)
	$(CROSS) build --release --target x86_64-unknown-linux-musl -p edgewasm-cli

build-aarch64: ## Static aarch64-unknown-linux-musl (cross + docker)
	$(CROSS) build --release --target aarch64-unknown-linux-musl -p edgewasm-cli

# No-docker fallback when the host is already aarch64 Linux:
build-linux-native: ## aarch64-unknown-linux-gnu using the native toolchain
	$(CARGO) build --release --target aarch64-unknown-linux-gnu -p edgewasm-cli

# ---------------------------------------------------------------------------
# Container
# ---------------------------------------------------------------------------
docker: ## Build the multi-stage container image
	docker build -t edgewasm-runtime:latest .

docker-run: docker ## Run the container locally
	docker run --rm -p 8080:8080 edgewasm-runtime:latest

# ---------------------------------------------------------------------------
# Benchmark / cleanup
# ---------------------------------------------------------------------------
bench: ## Benchmark harness (implemented in STEP 5/6)
	$(CARGO) run --release -p edgewasm-cli --example bench -- --modules-dir $(MODULES)

clean: ## Remove build artifacts
	$(CARGO) clean
	rm -rf examples/functions/*/target
