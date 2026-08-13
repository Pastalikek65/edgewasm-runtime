//! Sample user function: request echo.
//!
//! Contract: echoes the HTTP request metadata (method, path, query, function
//! id, platform version) plus the raw request body back as JSON. This is the
//! canonical "does the data binding work" test — metadata arrives via the
//! `EDGEWASM_*` environment variables the gateway projects, the body via
//! WASI `stdin`, and the response via `stdout`.
//!
//! Build: `cargo build --release --target wasm32-wasip1`

use std::io::{Read, Write};

fn main() {
    let mut body = String::new();
    std::io::stdin()
        .read_to_string(&mut body)
        .expect("read request body from stdin");

    let response = serde_json::json!({
        "method": std::env::var("EDGEWASM_METHOD").unwrap_or_default(),
        "path": std::env::var("EDGEWASM_PATH").unwrap_or_default(),
        "query": std::env::var("EDGEWASM_QUERY").ok(),
        "func_id": std::env::var("EDGEWASM_FUNC_ID").unwrap_or_default(),
        "version": std::env::var("EDGEWASM_VERSION").unwrap_or_default(),
        "content_type": std::env::var("HTTP_CONTENT_TYPE").ok(),
        "body": body,
    });

    let mut stdout = std::io::stdout();
    stdout
        .write_all(response.to_string().as_bytes())
        .expect("write response to stdout");
    stdout.flush().expect("flush stdout");
}
