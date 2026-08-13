//! Sample user function: JSON processing.
//!
//! Contract: reads a JSON document from WASI `stdin`, computes statistics
//! over its `values[]` array (sum, count, average), and writes the result as
//! JSON to `stdout` — which the gateway streams back as the HTTP response
//! body. Invalid input is reported on `stderr` and the process exits
//! non-zero (the gateway maps that to `502 non_zero_exit`).
//!
//! Build: `cargo build --release --target wasm32-wasip1`

use std::io::{Read, Write};

fn main() {
    let mut input = String::new();
    if let Err(e) = std::io::stdin().read_to_string(&mut input) {
        eprintln!("error: failed to read stdin: {e}");
        std::process::exit(1);
    }

    let parsed: serde_json::Value = match serde_json::from_str(&input) {
        Ok(value) => value,
        Err(e) => {
            eprintln!("error: invalid JSON input: {e}");
            std::process::exit(1);
        }
    };

    let values = match parsed.get("values").and_then(serde_json::Value::as_array) {
        Some(values) => values,
        None => {
            eprintln!("error: input must be an object with a `values` array");
            std::process::exit(1);
        }
    };

    let mut sum: f64 = 0.0;
    let mut count: u64 = 0;
    for value in values {
        match value.as_f64() {
            Some(number) => {
                sum += number;
                count += 1;
            }
            None => {
                eprintln!("error: `values` must contain only numbers");
                std::process::exit(1);
            }
        }
    }

    let response = serde_json::json!({
        "sum": sum,
        "count": count,
        "average": if count > 0 { sum / count as f64 } else { 0.0 },
    });

    let mut stdout = std::io::stdout();
    stdout
        .write_all(response.to_string().as_bytes())
        .expect("write response to stdout");
    stdout.flush().expect("flush stdout");
}
