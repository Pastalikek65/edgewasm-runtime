//! Sample user function: memory exhaustion.
//!
//! Used by the e2e suite to prove the 64 MiB sandbox cap: the module grows
//! its linear memory in 8 MiB chunks until `StoreLimits` refuses the
//! allocation. With `trap_on_grow_failure` (the default) the refusal traps
//! deterministically and the invocation fails with
//! `memory_limit_exceeded` — never a host OOM.
//!
//! Build: `cargo build --release --target wasm32-wasip1`

fn main() {
    // Touch every byte so the pages are actually committed (memory.grow),
    // not just reserved.
    let mut blocks: Vec<Vec<u8>> = Vec::new();
    loop {
        blocks.push(vec![0u8; 8 * 1024 * 1024]);
    }
}
