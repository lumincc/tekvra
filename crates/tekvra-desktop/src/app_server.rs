//! Host protocol layer (design P-D3/P-D4): owns the `tekvra app-server` child process,
//! speaks newline-delimited JSON-RPC 2.0 over its stdio, correlates request ids, and
//! fans notifications and server-initiated requests out to one callback.
//!
//! The shell never links Tekvra crates; the protocol is the only contract. This module
//! compiles without the `shell` feature so headless tests run it against the replay
//! backend without a webview.

#![forbid(unsafe_code)]
#![deny(clippy::dbg_macro)]

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

/// How long the handshake waits for the backend's `initialize` response.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Everything that can go wrong while driving the backend child.
#[derive(Debug)]
pub enum HostError {
    /// No backend executable could be resolved.
    Resolve(String),
    /// The child process failed to start.
    Spawn(std::io::Error),
    /// The `initialize` handshake failed or timed out.
    Handshake(String),
    /// The backend answered the request with a JSON-RPC error.
    Rpc(RpcError),
    /// The backend exited (or was killed); pending state is abandoned (fail-closed).
    Closed(String),
    /// Writing to the backend's stdin failed.
    Io(std::io::Error),
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Resolve(m) => write!(f, "backend not found: {m}"),
            Self::Spawn(e) => write!(f, "failed to spawn backend: {e}"),
            Self::Handshake(m) => write!(f, "handshake failed: {m}"),
            Self::Rpc(e) => write!(f, "backend error {}: {}", e.code, e.message),
            Self::Closed(m) => write!(f, "backend closed: {m}"),
            Self::Io(e) => write!(f, "backend I/O error: {e}"),
        }
    }
}

impl std::error::Error for HostError {}

/// A JSON-RPC error object from the backend.
#[derive(Debug, Clone)]
pub struct RpcError {
    /// Standard or server-defined error code.
    pub code: i64,
    /// Human-readable message.
    pub message: String,
    /// Optional structured details.
    pub data: Option<Value>,
}

/// One inbound frame from the backend, after response correlation is handled internally.
#[derive(Debug)]
pub enum InboundMessage {
    /// A notification frame (`method`, no `id`).
    Notification {
        /// Notification method name.
        method: String,
        /// Notification payload.
        params: Option<Value>,
    },
    /// A server-initiated request awaiting a correlated [`Host::respond`].
    ServerRequest {
        /// Request id to echo back in `respond`.
        id: Value,
        /// Request method name.
        method: String,
        /// Request payload.
        params: Option<Value>,
    },
    /// The backend exited; `code` is its exit status when known.
    Exited {
        /// Exit status when the child could be waited on.
        code: Option<i32>,
    },
}

/// Callback invoked for every inbound frame; set before the reader starts.
pub type InboundCallback = Arc<dyn Fn(InboundMessage) + Send + Sync>;

/// Spawn options. `binary` bypasses resolution (tests point it at the replay backend);
/// `None` resolves `tekvra` through the documented order.
pub struct SpawnConfig {
    /// Receives every notification, server request, and the exit event.
    pub callback: InboundCallback,
    /// Explicit backend path; skips `TEKVRA_BIN` / `target/release` / `PATH` resolution.
    pub binary: Option<std::path::PathBuf>,
}

/// Pending-request registry shared between the host methods and the reader thread.
/// `exited` flips under the same lock that drains the map, so a request racing the
/// backend's exit still fails closed instead of hanging.
struct PendingState {
    exited: bool,
    map: HashMap<String, mpsc::SyncSender<Result<Value, HostError>>>,
}

/// Handle to a running `tekvra app-server` child process.
pub struct Host {
    stdin: Mutex<ChildStdin>,
    child: Arc<Mutex<Child>>,
    next_id: AtomicI64,
    pending: Arc<Mutex<PendingState>>,
}

impl Host {
    /// Resolves and spawns the backend, starts the reader, performs the
    /// `initialize`/`initialized` handshake.
    pub fn spawn(config: SpawnConfig) -> Result<Self, HostError> {
        let binary = match config.binary {
            Some(path) => path,
            None => resolve_binary()?,
        };
        let mut command = Command::new(binary);
        command
            .arg("app-server")
            .arg("--listen")
            .arg("stdio://")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        // A console-subsystem backend spawned by a GUI-shell process opens a visible
        // console window on Windows; closing that window kills the backend and, with
        // it, the shell (fail-closed). CREATE_NO_WINDOW keeps the backend headless.
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command.spawn().map_err(HostError::Spawn)?;

        let stdin = child.stdin.take().expect("child stdin");
        let stdout = child.stdout.take().expect("child stdout");
        let child = Arc::new(Mutex::new(child));

        let host = Self {
            stdin: Mutex::new(stdin),
            child: Arc::clone(&child),
            next_id: AtomicI64::new(2),
            pending: Arc::new(Mutex::new(PendingState {
                exited: false,
                map: HashMap::new(),
            })),
        };
        start_reader(stdout, child, Arc::clone(&host.pending), config.callback);

        // Handshake: `initialize` request, then the `initialized` notification.
        let result = host.send_request(
            1,
            "initialize",
            json!({
                "clientInfo": {
                    "name": "tekvra-desktop-poc",
                    "title": "Tekvra Desktop PoC",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "capabilities": {},
            }),
            Some(HANDSHAKE_TIMEOUT),
        );
        if let Err(e) = result {
            return Err(HostError::Handshake(e.to_string()));
        }
        host.write_frame(json!({ "jsonrpc": "2.0", "method": "initialized" }))?;
        Ok(host)
    }

    /// Sends a request and waits indefinitely for its response.
    ///
    /// Errors map onto [`HostError`]: a JSON-RPC error body becomes [`HostError::Rpc`];
    /// a backend exit fails every in-flight and later request closed.
    pub fn request(&self, method: &str, params: Value) -> Result<Value, HostError> {
        self.request_with_timeout(method, params, None)
    }

    /// [`Host::request`] with an optional wait timeout (a timeout maps to `Closed`).
    pub fn request_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, HostError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.send_request(id, method, params, timeout)
    }

    fn send_request(
        &self,
        id: i64,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, HostError> {
        let key = id.to_string();
        let (tx, rx) = mpsc::sync_channel::<Result<Value, HostError>>(1);

        {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if pending.exited {
                return Err(HostError::Closed("backend has exited".to_owned()));
            }
            pending.map.insert(key.clone(), tx);
        }

        if let Err(e) = self.write_frame(json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params,
        })) {
            self.pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .map
                .remove(&key);
            return Err(e);
        }

        let result = match timeout {
            Some(timeout) => match rx.recv_timeout(timeout) {
                Ok(result) => result,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    Err(HostError::Closed("request timed out".to_owned()))
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => Err(HostError::Closed(
                    "backend exited while request was pending".to_owned(),
                )),
            },
            None => match rx.recv() {
                Ok(result) => result,
                Err(_) => Err(HostError::Closed(
                    "backend exited while request was pending".to_owned(),
                )),
            },
        };
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .map
            .remove(&key);
        result
    }

    /// Answers a server-initiated request by echoing its id back with a `result`.
    pub fn respond(&self, id: &Value, result: Value) -> Result<(), HostError> {
        self.write_frame(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
    }

    /// Kills the backend child and closes its stdin; pending requests fail closed.
    pub fn shutdown(&self) {
        let mut child = self
            .child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = child.kill();
        let _ = child.wait();
    }

    fn write_frame(&self, frame: Value) -> Result<(), HostError> {
        let line =
            serde_json::to_string(&frame).map_err(|e| HostError::Io(std::io::Error::other(e)))?;
        let mut stdin = self
            .stdin
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        writeln!(stdin, "{line}").map_err(HostError::Io)?;
        stdin.flush().map_err(HostError::Io)
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let mut child = self
            .child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = child.kill();
    }
}

/// Resolves the backend executable in the documented order (design P-D3, extended for
/// the installer): `TEKVRA_BIN`, then the `tekvra[.exe]` sidecar shipped beside this
/// executable by the installer, then `target/release/tekvra[.exe]` relative to the
/// current directory and to the crate, then `PATH`.
pub fn resolve_binary() -> Result<std::path::PathBuf, HostError> {
    if let Some(path) = std::env::var_os("TEKVRA_BIN") {
        let path = std::path::PathBuf::from(path);
        return if path.is_file() {
            Ok(path)
        } else {
            Err(HostError::Resolve(format!(
                "TEKVRA_BIN points to a missing file: {}",
                path.display()
            )))
        };
    }

    // The sidecar shipped beside the shell by the installer (`bundle.externalBin`), then
    // the crate-relative dev layout, then PATH. Windows candidates carry the `.exe` suffix.
    let exe_name = format!("tekvra{}", std::env::consts::EXE_SUFFIX);
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join(&exe_name));
    }
    candidates.push(std::path::Path::new("target/release").join(&exe_name));
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.ancestors().nth(3)
    {
        candidates.push(dir.join("target/release").join(&exe_name));
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            candidates.push(dir.join(&exe_name));
        }
    }
    candidates
        .into_iter()
        .find(|path| path.is_file())
        .ok_or_else(|| {
            HostError::Resolve(format!(
                "no candidate: TEKVRA_BIN, {exe_name} beside the executable, target/release/{exe_name}, PATH"
            ))
        })
}

/// Canonical key for a JSON-RPC id value (raw string for `"id": "srv_req_1"`,
/// decimal text for numeric ids).
fn id_key(id: &Value) -> Option<String> {
    match id {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Reader loop: classifies inbound frames, routes responses to pending slots, and
/// forwards notifications and server requests to the callback. On EOF it drains every
/// pending request closed and reports the exit.
fn start_reader(
    stdout: std::process::ChildStdout,
    child: Arc<Mutex<Child>>,
    pending: Arc<Mutex<PendingState>>,
    callback: InboundCallback,
) {
    std::thread::spawn(move || {
        let reader = std::io::BufReader::new(stdout);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            let Ok(frame) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            let method = frame
                .get("method")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let id = frame.get("id").cloned();

            match (method, id) {
                (Some(method), None) => {
                    callback(InboundMessage::Notification {
                        method,
                        params: frame.get("params").cloned(),
                    });
                }
                (Some(method), Some(id)) => {
                    callback(InboundMessage::ServerRequest {
                        id,
                        method,
                        params: frame.get("params").cloned(),
                    });
                }
                (None, Some(id)) => {
                    let result = if let Some(err) = frame.get("error") {
                        Err(HostError::Rpc(RpcError {
                            code: err.get("code").and_then(Value::as_i64).unwrap_or(-1),
                            message: err
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown error")
                                .to_owned(),
                            data: err.get("data").cloned(),
                        }))
                    } else {
                        Ok(frame.get("result").cloned().unwrap_or(Value::Null))
                    };
                    if let Some(key) = id_key(&id)
                        && let Some(tx) = pending
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .map
                            .remove(&key)
                    {
                        let _ = tx.send(result);
                    }
                }
                (None, None) => {}
            }
        }

        // EOF: fail closed. Flip `exited` and drain all pending slots under one lock so
        // a request racing the exit cannot register after the drain.
        {
            let mut state = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.exited = true;
            for (_, tx) in state.map.drain() {
                let _ = tx.send(Err(HostError::Closed(
                    "backend exited while request was pending".to_owned(),
                )));
            }
        }
        let code = child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .wait()
            .ok()
            .and_then(|status| status.code());
        callback(InboundMessage::Exited { code });
    });
}
