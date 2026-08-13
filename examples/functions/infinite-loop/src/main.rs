//! Sample user function: deliberate infinite loop.
//!
//! Used by the e2e suite to prove deterministic termination: the epoch/fuel
//! watchdog must interrupt this module and the gateway must answer
//! `504 invocation_interrupted` — never hang the host.
//!
//! Build: `cargo build --release --target wasm32-wasip1`

fn main() {
    loop {
        // Unbounded busy loop; the sandbox's epoch watchdog interrupts it.
    }
}
