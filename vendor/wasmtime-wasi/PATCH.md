# Vendored `wasmtime-wasi` patch

`wasmtime-wasi` 47.0.3 is vendored here and wired in from the workspace root
via `[patch.crates-io]`, carrying a single behavioral fix. Everything else is
byte-for-byte the upstream crate (Apache-2.0 WITH LLVM-exception; see the
included `LICENSE`).

## The bug

The preview1 adapter's `fd_read` and `fd_write` implementations call
`first_non_empty_iovec` / `first_non_empty_ciovec` and then read from / write
to **only that first non-empty iovec**. Any additional iovecs are silently
ignored:

- `fd_write` to stdout/stderr/files with more than one iovec truncates the
  output after the first buffer.
- `fd_read` from stdin/files with more than one iovec fills only the first
  buffer.

This is real-world data loss: musl's stdio (used by wasi-sdk C programs)
emits `writev`-style multi-iovec calls to stdout, and POSIX `readv`/`writev`
semantics are part of the WASI preview1 contract. Rust programs that write
single contiguous buffers (the common `println!` path) are unaffected, which
is why the shipped Rust examples never surfaced it.

## The fix (in `src/p1.rs`)

- `fd_write_impl` (shared by `fd_write` and `fd_pwrite`): collects every
  non-empty iovec and writes them **in order**, summing the byte count; the
  file cursor advances by the running total so multi-iovec writes land
  contiguously. Append-mode files still append.
- `fd_read`: collects every non-empty iovec and fills them **in order** until
  the data is exhausted (a short read ends the loop), for both files and the
  stdin stream; the file cursor advances accordingly.

Fuel accounting is preserved (one charge per iovec array plus one per buffer,
mirroring the original `consume_fuel_for_array` behavior).

`fd_pread`/`fd_pwrite` are covered through the shared `fd_write_impl`; the
standalone `fd_pread` implementation is left untouched because this runtime
never preopens files (no host filesystem access), so it is unreachable here.

## Revisit

Upstream fixed this in later wasmtime releases. When the runtime upgrades
past wasmtime 47, verify `first_non_empty_iovec`/`first_non_empty_ciovec`
usage in the p1 adapter is gone, then delete this directory and the
`[patch.crates-io]` section in `Cargo.toml`. The regression test
`crates/edgewasm-runtime/tests/sandbox.rs::multi_iovec_stdout_and_stdin`
asserts the correct behavior and will catch any regression.
