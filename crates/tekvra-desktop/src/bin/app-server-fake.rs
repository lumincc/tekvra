//! Minimal stdio JSON-RPC backend for host-layer tests. It completes the `initialize`
//! handshake, answers every request with `{}` except `thread/start`, which it never
//! answers (and never exits from), so a test can keep a request in flight until the host
//! tears the child down.

#![forbid(unsafe_code)]

use std::io::{BufRead, Write};

use serde_json::{Value, json};

fn main() {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let Ok(frame) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
        let Some(id) = frame.get("id") else {
            continue;
        };
        if method == "thread/start" {
            // Park forever: the test kills the process through the host.
            loop {
                std::thread::park();
            }
        }
        let result = if method == "initialize" {
            json!({ "userAgent": "app-server-fake" })
        } else {
            json!({})
        };
        let _ = writeln!(
            stdout,
            "{}",
            json!({ "jsonrpc": "2.0", "id": id, "result": result })
        );
        let _ = stdout.flush();
    }
}
