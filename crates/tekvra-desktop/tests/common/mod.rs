//! Test helper: spawns a replay backend over stdio and speaks newline-delimited JSON-RPC.
#![forbid(unsafe_code)]

use std::io::Write;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

pub struct TestClient {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    events: mpsc::Receiver<Value>,
    /// Every frame the backend has emitted, in arrival order, with the flag that marks
    /// a frame as consumed by a `wait_until`. A loaded backend can write a later step's
    /// frame before the response to the request that started it, so each wait claims
    /// only its own frame instead of discarding the frames it walked past.
    log: Arc<Mutex<Vec<(Value, bool)>>>,
    next_id: u64,
}

impl TestClient {
    /// Spawns `app-server-replay` with `envs`; `REPLAY_DELAY_MS`/`REPLAY_DELTA_DELAY_MS`
    /// default to 0 so tests stay fast.
    pub fn spawn(envs: &[(&str, &str)]) -> Self {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_app-server-replay"));
        cmd.env("REPLAY_DELAY_MS", "0")
            .env("REPLAY_DELTA_DELAY_MS", "0")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn replay backend");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");

        let (tx, events) = mpsc::channel::<Value>();
        let log = Arc::new(Mutex::new(Vec::new()));
        let log_tx = Arc::clone(&log);
        std::thread::spawn(move || {
            use std::io::BufRead;
            let reader = std::io::BufReader::new(stdout);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                eprintln!("[test-client] <- {value}");
                log_tx.lock().unwrap().push((value.clone(), false));
                if tx.send(value).is_err() {
                    break;
                }
            }
        });

        Self {
            child,
            stdin,
            events,
            log,
            next_id: 0,
        }
    }

    /// Snapshot of every frame the backend has emitted so far, in order.
    pub fn frames(&self) -> Vec<Value> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .map(|(frame, _)| frame.clone())
            .collect()
    }

    /// Sends a request and returns its id.
    pub fn request(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.write(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        id
    }

    /// Sends a bare notification.
    pub fn notify(&mut self, method: &str) {
        self.write(json!({ "jsonrpc": "2.0", "method": method }));
    }

    /// Responds to a server-initiated request by id.
    pub fn respond(&mut self, id: &Value, result: Value) {
        self.write(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    fn write(&mut self, frame: Value) {
        eprintln!("[test-client] -> {frame}");
        writeln!(self.stdin, "{frame}").expect("write stdin");
        self.stdin.flush().expect("flush stdin");
    }

    /// Performs the `initialize`/`initialized` handshake.
    pub fn handshake(&mut self) {
        let id = self.request(
            "initialize",
            json!({ "clientInfo": { "name": "tekvra-desktop-test", "version": "0.0.0" } }),
        );
        self.wait_result(id, "initialize");
        self.notify("initialized");
    }

    /// Returns the frames up to and including the first unconsumed frame that `pred`
    /// matches, claiming that frame. Frames that arrived before this call started stay
    /// eligible, so a backend that emits a later step's frame ahead of an earlier
    /// response still satisfies both waits. Panics after `timeout` with every frame
    /// the backend has emitted so far.
    pub fn wait_until(&self, pred: &dyn Fn(&Value) -> bool, timeout: Duration) -> Vec<Value> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            {
                let mut log = self.log.lock().unwrap();
                if let Some(pos) = log
                    .iter()
                    .position(|(frame, consumed)| !consumed && pred(frame))
                {
                    log[pos].1 = true;
                    return log[..=pos].iter().map(|(frame, _)| frame.clone()).collect();
                }
            }
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                panic!("timed out; collected: {:#?}", self.frames());
            };
            match self.events.recv_timeout(remaining) {
                Ok(_frame) => continue,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    panic!("timed out; collected: {:#?}", self.frames());
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("backend exited; collected: {:#?}", self.frames());
                }
            }
        }
    }

    /// Waits for the success result of request `id`.
    pub fn wait_result(&mut self, id: u64, what: &str) -> Value {
        let frame = self.wait_until(
            &|f: &Value| f.get("id").and_then(Value::as_u64) == Some(id),
            Duration::from_secs(5),
        );
        let last = frame.last().expect("matched frame");
        assert!(
            last.get("error").is_none(),
            "{what} returned an error: {last}"
        );
        last["result"].clone()
    }

    /// Waits for the next notification with the given method; returns its params.
    pub fn wait_notification(&mut self, method: &str) -> Value {
        let frame = self.wait_until(
            &|f: &Value| f.get("method").and_then(Value::as_str) == Some(method),
            Duration::from_secs(5),
        );
        frame.last().unwrap()["params"].clone()
    }
}

impl Drop for TestClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Counts frames whose `method` equals `method`.
pub fn count_notifications(frames: &[Value], method: &str) -> usize {
    frames
        .iter()
        .filter(|f| f.get("method").and_then(Value::as_str) == Some(method))
        .count()
}
