//! Host protocol layer (design P-D3/P-D4): owns the `tekvra app-server` child process,
//! speaks newline-delimited JSON-RPC 2.0 over its stdio, correlates request ids, and
//! fans notifications, server-initiated requests, and connection lifecycle events out to
//! one callback.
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

/// How long a teardown waits for the child to exit after its stdin closes before killing it.
const EXIT_GRACE: Duration = Duration::from_secs(3);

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
    /// There is no backend (it exited, was killed, or never started); pending state is
    /// abandoned (fail-closed).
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

/// Backend connection lifecycle, emitted from the spawn and reader paths so a client
/// derives its indicator and composer gating from the host alone (design D4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionEvent {
    /// A backend process is about to be spawned (first start or a restart).
    Connecting,
    /// The `initialize` handshake completed; requests can flow.
    Connected,
    /// The current backend is being replaced by a fresh one.
    Restarting,
    /// No backend is running: resolution, spawn, or handshake failure, or the child exited.
    Disconnected {
        /// What happened, in one sentence.
        cause: String,
    },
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
    /// Connection lifecycle change.
    Connection(ConnectionEvent),
}

impl InboundMessage {
    /// The lifecycle event of a `Connection` frame, if this is one.
    #[must_use]
    pub fn connection(&self) -> Option<&ConnectionEvent> {
        match self {
            Self::Connection(event) => Some(event),
            _ => None,
        }
    }
}

/// Callback invoked for every inbound frame; set before the reader starts.
pub type InboundCallback = Arc<dyn Fn(InboundMessage) + Send + Sync>;

/// Spawn options. `binary` bypasses resolution (tests point it at the replay backend);
/// `None` resolves `tekvra` through the documented order.
#[derive(Clone)]
pub struct SpawnConfig {
    /// Receives every notification, server request, and connection event.
    pub callback: InboundCallback,
    /// Explicit backend path; skips `TEKVRA_BIN` / sidecar / dev path / `PATH` resolution.
    pub binary: Option<std::path::PathBuf>,
    /// Working directory for the backend; `None` inherits this process's. The app-server
    /// loads configuration once at startup, so a client that changes the workspace restarts
    /// the backend in that directory through [`Host::restart_with`] (design D5).
    pub cwd: Option<std::path::PathBuf>,
}

/// Pending-request registry shared between the host methods and the reader thread.
/// `exited` flips under the same lock that drains the map, so a request racing the
/// backend's exit still fails closed instead of hanging; `replaced` marks an exit the
/// host itself caused through a restart, which the reader then does not report.
#[derive(Default)]
struct PendingState {
    exited: bool,
    replaced: bool,
    map: HashMap<String, mpsc::SyncSender<Result<Value, HostError>>>,
}

/// Everything one live child owns. The reader thread holds its own clones of `child` and
/// `pending`, so dropping the host never leaves the reader with a dangling reference.
struct Live {
    stdin: ChildStdin,
    child: Arc<Mutex<Child>>,
    pending: Arc<Mutex<PendingState>>,
}

/// Handle to the backend connection: a running `tekvra app-server` child, or none after a
/// failure or exit (until [`Host::restart`]).
pub struct Host {
    /// The current child; `None` while disconnected.
    live: Mutex<Option<Live>>,
    /// Why the current (or last) connection ended.
    last_error: Mutex<Option<String>>,
    next_id: AtomicI64,
    /// Kept so [`Host::restart`] respawns the same backend; replaced by `restart_with`.
    config: Mutex<SpawnConfig>,
}

impl Host {
    /// Resolves and spawns the backend, starts the reader, and performs the
    /// `initialize`/`initialized` handshake. Lifecycle events reach the callback
    /// (`Connecting`, then `Connected` or `Disconnected`); a failure also returns here
    /// with the child already stopped.
    pub fn spawn(config: SpawnConfig) -> Result<Self, HostError> {
        let (host, outcome) = Self::launch(config);
        outcome.map(|()| host)
    }

    /// [`Host::spawn`] that never fails: a backend that cannot be resolved, spawned, or
    /// handshaken leaves a disconnected host (requests answer [`HostError::Closed`]) whose
    /// [`Host::restart`] tries again; the cause reaches the callback as `Disconnected`.
    #[must_use]
    pub fn start(config: SpawnConfig) -> Self {
        Self::launch(config).0
    }

    fn launch(config: SpawnConfig) -> (Self, Result<(), HostError>) {
        // `open` emits `Connecting` before the attempt and the outcome after it.
        let host = Self {
            live: Mutex::new(None),
            last_error: Mutex::new(None),
            next_id: AtomicI64::new(2),
            config: Mutex::new(config),
        };
        let outcome = host.open();
        (host, outcome)
    }

    /// Resolves and spawns a fresh child and completes the handshake, replacing any
    /// previous one. Every pending request on the old child fails closed first. Emits
    /// `Restarting`, then `Connecting`, then `Connected` or `Disconnected`.
    /// Resolves and spawns a fresh child and completes the handshake, replacing any
    /// previous one. Every pending request on the old child fails closed first. Emits
    /// `Restarting`, then `Connecting`, then `Connected` or `Disconnected`.
    pub fn restart(&self) -> Result<(), HostError> {
        self.restart_with(self.config_snapshot())
    }

    /// [`Host::restart`] with new spawn options — a workspace change restarts the backend
    /// in that directory because the app-server loads configuration once at startup
    /// (design D5). `config` is complete (callback included) and becomes the options
    /// later plain restarts reuse.
    pub fn restart_with(&self, config: SpawnConfig) -> Result<(), HostError> {
        (self.config_snapshot().callback)(InboundMessage::Connection(ConnectionEvent::Restarting));
        self.teardown(true);
        *self
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = config;
        self.open()
    }

    /// The current spawn options (callback, binary, working directory).
    #[must_use]
    pub fn config_snapshot(&self) -> SpawnConfig {
        self.config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The backend's configured working directory, when one was set.
    #[must_use]
    pub fn cwd(&self) -> Option<std::path::PathBuf> {
        self.config_snapshot().cwd
    }

    /// Whether a backend child is running (true between `Connected` and `Disconnected`).
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// The lifecycle event a client should display right now.
    #[must_use]
    pub fn connection_event(&self) -> ConnectionEvent {
        match self.disconnect_cause() {
            Some(cause) if !self.is_connected() => ConnectionEvent::Disconnected { cause },
            _ => ConnectionEvent::Connected,
        }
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

    /// Why the host is disconnected, when it is.
    #[must_use]
    pub fn disconnect_cause(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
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
        let frame = json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params,
        });

        {
            let mut live = self
                .live
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(current) = live.as_mut() else {
                return Err(self.closed_error());
            };
            {
                let mut pending = current
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if pending.exited {
                    return Err(HostError::Closed("backend has exited".to_owned()));
                }
                pending.map.insert(key.clone(), tx);
            }
            if let Err(e) = write_line(&mut current.stdin, &frame) {
                current
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .map
                    .remove(&key);
                return Err(e);
            }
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
        if let Some(current) = self
            .live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            current
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .map
                .remove(&key);
        }
        result
    }

    /// Answers a server-initiated request by echoing its id back with a `result`.
    pub fn respond(&self, id: &Value, result: Value) -> Result<(), HostError> {
        let mut live = self
            .live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(current) = live.as_mut() else {
            return Err(self.closed_error());
        };
        write_line(
            &mut current.stdin,
            &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        )
    }

    /// Stops the backend child and fails every pending request closed; the reader reports
    /// `Disconnected` once it observes the exit.
    pub fn shutdown(&self) {
        self.teardown(false);
    }

    /// Spawns a child and completes the handshake, installing it as the current live
    /// backend on success. The `Connecting` event precedes the attempt; a failure kills
    /// the child, records the cause, reports `Disconnected`, and is returned.
    fn open(&self) -> Result<(), HostError> {
        let config = self.config_snapshot();
        (config.callback)(InboundMessage::Connection(ConnectionEvent::Connecting));
        let mut live = match spawn_child(&config) {
            Ok(live) => live,
            Err(e) => return Err(self.record_failure(e)),
        };
        if let Err(e) = handshake(&mut live) {
            // The reader must not report this exit as a second `Disconnected`.
            fail_pending(&live, true);
            stop_child(live);
            return Err(self.record_failure(e));
        }
        *self
            .live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(live);
        self.last_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        (config.callback)(InboundMessage::Connection(ConnectionEvent::Connected));
        Ok(())
    }

    fn record_failure(&self, error: HostError) -> HostError {
        let cause = error.to_string();
        *self
            .last_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cause.clone());
        (self.config_snapshot().callback)(InboundMessage::Connection(
            ConnectionEvent::Disconnected { cause },
        ));
        error
    }

    fn closed_error(&self) -> HostError {
        HostError::Closed(
            self.disconnect_cause()
                .unwrap_or_else(|| "backend is not running".to_owned()),
        )
    }

    /// Takes the current child (if any) and stops it, failing its pending requests closed.
    fn teardown(&self, replaced: bool) {
        let current = self
            .live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(live) = current {
            fail_pending(&live, replaced);
            stop_child(live);
            if !replaced {
                self.last_error
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get_or_insert_with(|| "backend shut down".to_owned());
            }
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.teardown(false);
    }
}

/// Marks the registry exited and drains every pending slot under one lock, so a request
/// racing the exit cannot register after the drain.
fn fail_pending(live: &Live, replaced: bool) {
    let mut state = live
        .pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state.exited = true;
    state.replaced = replaced;
    for (_, tx) in state.map.drain() {
        let _ = tx.send(Err(HostError::Closed(
            "backend exited while request was pending".to_owned(),
        )));
    }
}

/// Stops a child: its stdin closes first so the backend can exit on its own, then it is
/// killed after [`EXIT_GRACE`].
fn stop_child(live: Live) {
    let Live { stdin, child, .. } = live;
    drop(stdin);
    let deadline = std::time::Instant::now() + EXIT_GRACE;
    let mut child = child
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while let Ok(None) = child.try_wait() {
        if std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn write_line(stdin: &mut ChildStdin, frame: &Value) -> Result<(), HostError> {
    let line = serde_json::to_string(frame).map_err(|e| HostError::Io(std::io::Error::other(e)))?;
    writeln!(stdin, "{line}").map_err(HostError::Io)?;
    stdin.flush().map_err(HostError::Io)
}

/// Resolves the backend, spawns it headless, and starts the reader thread.
fn spawn_child(config: &SpawnConfig) -> Result<Live, HostError> {
    let binary = match &config.binary {
        Some(path) => path.clone(),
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
    if let Some(cwd) = &config.cwd {
        command.current_dir(cwd);
    }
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
    let live = Live {
        stdin,
        child: Arc::clone(&child),
        pending: Arc::new(Mutex::new(PendingState::default())),
    };
    start_reader(
        stdout,
        child,
        Arc::clone(&live.pending),
        Arc::clone(&config.callback),
    );
    Ok(live)
}

/// Handshake: `initialize` request, then the `initialized` notification.
fn handshake(live: &mut Live) -> Result<(), HostError> {
    let (tx, rx) = mpsc::sync_channel::<Result<Value, HostError>>(1);
    live.pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .map
        .insert("1".to_owned(), tx);
    let frame = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "clientInfo": {
                "name": "tekvra-desktop",
                "title": "Tekvra Desktop",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "capabilities": {},
        }
    });
    write_line(&mut live.stdin, &frame).map_err(|e| HostError::Handshake(e.to_string()))?;
    match rx.recv_timeout(HANDSHAKE_TIMEOUT) {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => return Err(HostError::Handshake(e.to_string())),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            return Err(HostError::Handshake(
                "no `initialize` response within the timeout".to_owned(),
            ));
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            return Err(HostError::Handshake(
                "backend exited during the handshake".to_owned(),
            ));
        }
    }
    write_line(
        &mut live.stdin,
        &json!({ "jsonrpc": "2.0", "method": "initialized" }),
    )
    .map_err(|e| HostError::Handshake(e.to_string()))
}

/// Resolves the backend executable in the documented order (design P-D3, extended for
/// the installer): `TEKVRA_BIN`, then the `tekvra[.exe]` sidecar shipped beside this
/// executable by the installer, then `target/release/tekvra[.exe]` relative to the
/// current directory and to the crate, then `PATH`.
pub fn resolve_binary() -> Result<std::path::PathBuf, HostError> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(std::path::Path::to_path_buf));
    let path: Vec<std::path::PathBuf> = std::env::var_os("PATH")
        .map(|value| std::env::split_paths(&value).collect())
        .unwrap_or_default();
    resolve_binary_with(
        std::env::var_os("TEKVRA_BIN")
            .as_deref()
            .map(std::path::Path::new),
        exe_dir.as_deref(),
        &path,
    )
}

/// [`resolve_binary`] with explicit inputs (so tests exercise the order without touching
/// the process environment): `env_override` is `TEKVRA_BIN`, `exe_dir` the directory of
/// the running executable (where the installer puts the sidecar), `path` the PATH entries.
pub fn resolve_binary_with(
    env_override: Option<&std::path::Path>,
    exe_dir: Option<&std::path::Path>,
    path: &[std::path::PathBuf],
) -> Result<std::path::PathBuf, HostError> {
    if let Some(path) = env_override {
        return if path.is_file() {
            Ok(path.to_path_buf())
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
    if let Some(dir) = exe_dir {
        candidates.push(dir.join(&exe_name));
        // `<crate>/target/<profile>/<exe>` -> `<crate>/target/release/<exe>`.
        if let Some(crate_dir) = dir.ancestors().nth(2) {
            candidates.push(crate_dir.join("target/release").join(&exe_name));
        }
    }
    candidates.push(std::path::Path::new("target/release").join(&exe_name));
    candidates.extend(path.iter().map(|dir| dir.join(&exe_name)));
    candidates
        .into_iter()
        .find(|candidate| candidate.is_file())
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
/// pending request closed and reports `Disconnected` with the exit status — unless the
/// host replaced the child itself (a restart), whose lifecycle events it already emits.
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
        let replaced = {
            let mut state = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.exited = true;
            for (_, tx) in state.map.drain() {
                let _ = tx.send(Err(HostError::Closed(
                    "backend exited while request was pending".to_owned(),
                )));
            }
            state.replaced
        };
        let status = child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .wait()
            .ok();
        if !replaced {
            callback(InboundMessage::Connection(ConnectionEvent::Disconnected {
                cause: exit_cause(status),
            }));
        }
    });
}

fn exit_cause(status: Option<std::process::ExitStatus>) -> String {
    match status {
        Some(status) if status.success() => "backend exited (code 0)".to_owned(),
        Some(status) => match status.code() {
            Some(code) => format!("backend exited (code {code})"),
            None => "backend exited (terminated by a signal)".to_owned(),
        },
        None => "backend exited".to_owned(),
    }
}
