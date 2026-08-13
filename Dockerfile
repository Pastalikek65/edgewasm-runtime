# syntax=docker/dockerfile:1
# ============================================================================
# EdgeWasm-Runtime — multi-stage container
#
#   Stage 1 (builder): musl static build of edgewasmd
#   Stage 2 (runtime): distroless static image, non-root, ~10MB image delta
# ============================================================================

# ------------------------------ Stage 1: builder -----------------------------
FROM rust:1-alpine AS builder
WORKDIR /app

# musl-dev provides the C toolchain for the static link.
RUN apk add --no-cache musl-dev

# Cache the dependency graph before copying sources (better layer reuse).
# Note: rust-toolchain.toml is intentionally NOT copied — the `rust:1-alpine`
# image already provides a stable toolchain, and copying it would make rustup
# download a second toolchain + the wasm target inside the image.
COPY Cargo.toml ./
COPY crates ./crates
# The [patch.crates-io] wasmtime-wasi override in Cargo.toml points here;
# without it `cargo build` fails to load the vendored crate.
COPY vendor ./vendor

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/app/target \
    cargo build --release -p edgewasm-cli && \
    cp /app/target/release/edgewasmd /app/edgewasmd

# ------------------------------ Stage 2: runtime -----------------------------
FROM gcr.io/distroless/static-debian12:nonroot

COPY --from=builder /app/edgewasmd /usr/local/bin/edgewasmd
COPY wasm-modules /wasm-modules

EXPOSE 8080
USER nonroot

ENTRYPOINT ["/usr/local/bin/edgewasmd", "serve", "--modules-dir", "/wasm-modules"]
