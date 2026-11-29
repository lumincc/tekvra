//! Launches the pinned `@modelcontextprotocol/server-everything` package for the MCP contract
//! suite, in either stdio or Streamable HTTP mode, and wires it to the real
//! [`ConfiguredMcpGateway`] with recording server→client hooks.
//!
//! The launcher is deliberately synchronous: `spawn_everything` is called from a `#[tokio::test]`
//! body, so it uses `std::process` plus blocking readiness probes and never hands a process pipe
//! across runtimes. For stdio, the probe child is killed once it answers `initialize`; the gateway
//! later spawns its own child from [`server_config`] (the crate's stdio transport owns that
//! process). For HTTP, the probed server stays alive and the gateway connects to [`base_url`].

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use serde_json::{Value, json};
use tekvra_config::{AgentSettings, McpServerConfig};
use tekvra_tools::mcp_client::ConfiguredMcpGateway;
use tekvra_tools::{McpElicitationHook, McpGateway, McpSamplingHook, McpServerHooks};
use url::Url;

/// Pinned npm version of `@modelcontextprotocol/server-everything` for the dual-era suites.
pub const SERVER_EVERYTHING_VERSION: &str = "2.4.0";

/// Newest pinned release that still answers the `server/discover` probe with `-32601` (the
/// republished 2.x line is dual-era, so a 2025-era contract run must launch this one).
pub const LEGACY_SERVER_EVERYTHING_VERSION: &str = "2026.8.31";
/// Pinned npm package name.
pub const SERVER_EVERYTHING_PACKAGE: &str = "@modelcontextprotocol/server-everything";
/// Fixed sampling completion text the harness answers `sampling/createMessage` with.
pub const SAMPLING_TEXT: &str = "contract sampling reply";

/// Gateway server name used by [`server_config`] and [`connect`].
pub const SERVER_NAME: &str = "everything";

/// Budget for the first `npx` start (a cold npm cache downloads the tarball).
const SPAWN_TIMEOUT: Duration = Duration::from_secs(180);
/// Per-line JSON-RPC reply budget.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// Bound on captured stderr per server.
const MAX_STDERR: usize = 8 * 1024;

/// Transport the everything server is launched on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EverythingMode {
    /// Newline-delimited JSON-RPC over stdio (argv[1] = `stdio`, the default).
    Stdio,
    /// Streamable HTTP endpoint at `/mcp` (argv[1] = `streamableHttp`).
    StreamableHttp,
}

impl EverythingMode {
    const fn argv(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::StreamableHttp => "streamableHttp",
        }
    }
}

/// Why the pinned package cannot serve the requested mode (missing tool, start failure, or a
/// transport this version does not ship). Call sites turn this into one counted skip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsupported {
    /// Requested mode.
    pub mode: EverythingMode,
    /// Human-readable cause.
    pub reason: String,
}

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} transport unavailable: {}", self.mode, self.reason)
    }
}

impl std::error::Error for Unsupported {}

/// A launched everything server: the probe `initialize` result, the HTTP base URL when relevant,
/// and the live child process (HTTP mode only).
pub struct EverythingServer {
    mode: EverythingMode,
    version: String,
    server_info: Option<Value>,
    protocol_version: Option<String>,
    base_url: Option<Url>,
    child: Option<Child>,
    _temp: tempfile::TempDir,
}

impl std::fmt::Debug for EverythingServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EverythingServer")
            .field("mode", &self.mode)
            .field("version", &self.version)
            .field("protocol_version", &self.protocol_version)
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

impl Drop for EverythingServer {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl EverythingServer {
    /// Transport this server was launched with.
    #[must_use]
    pub const fn mode(&self) -> EverythingMode {
        self.mode
    }

    /// `http://127.0.0.1:<port>/mcp` for Streamable HTTP, `None` for stdio.
    #[must_use]
    pub fn base_url(&self) -> Option<&Url> {
        self.base_url.as_ref()
    }

    /// The `initialize` result captured by the launch probe (`protocolVersion`, `serverInfo`,
    /// `capabilities`), when the probe succeeded.
    #[must_use]
    pub fn server_info(&self) -> Option<&Value> {
        self.server_info.as_ref()
    }

    /// The protocol version the server negotiated in the launch probe, when observed.
    #[must_use]
    pub fn protocol_version(&self) -> Option<&str> {
        self.protocol_version.as_deref()
    }
}

/// Spawns the pinned everything server in `mode` and waits until it is ready to serve.
///
/// # Errors
/// Returns [`Unsupported`] when `npx` is missing, the package cannot be launched (for example no
/// network and an empty npm cache), or the server does not become ready in time.
pub fn spawn_everything(mode: EverythingMode) -> Result<EverythingServer, Unsupported> {
    spawn_everything_versioned(mode, SERVER_EVERYTHING_VERSION)
}

/// Spawns a specific `server-everything` release in `mode` (see
/// [`LEGACY_SERVER_EVERYTHING_VERSION`]).
///
/// # Errors
/// Same conditions as [`spawn_everything`].
pub fn spawn_everything_versioned(
    mode: EverythingMode,
    version: &str,
) -> Result<EverythingServer, Unsupported> {
    let temp = tempfile::TempDir::new().map_err(|err| Unsupported {
        mode,
        reason: format!("cannot create temp dir: {err}"),
    })?;
    match mode {
        EverythingMode::Stdio => spawn_stdio(mode, version.to_string(), temp),
        EverythingMode::StreamableHttp => spawn_http(mode, version.to_string(), temp),
    }
}

/// The `[mcp_servers.<name>]` configuration (as the config crate deserializes it) that connects
/// the real gateway to `server`.
#[must_use]
pub fn server_config(server: &EverythingServer) -> Value {
    let mut config = json!({
        "enabled": true,
        "sampling": true,
        "startup_timeout_sec": SPAWN_TIMEOUT.as_secs(),
        "tool_timeout_sec": 60,
    });
    match server.mode {
        EverythingMode::Stdio => {
            config["command"] = json!("npx");
            config["args"] = json!([
                "-y",
                format!("{SERVER_EVERYTHING_PACKAGE}@{}", server.version),
                EverythingMode::Stdio.argv(),
            ]);
        }
        EverythingMode::StreamableHttp => {
            let Some(url) = server.base_url.as_ref() else {
                config["url"] = Value::Null;
                return json!({ "mcp_servers": { SERVER_NAME: config } });
            };
            config["url"] = json!(url.as_str());
            config["session"] = json!(true);
            config["http_header_timeout_sec"] = json!(60);
            config["http_idle_timeout_sec"] = json!(30);
        }
    }
    json!({ "mcp_servers": { SERVER_NAME: config } })
}

/// Client-side behaviour for [`connect`].
#[derive(Debug, Clone, Copy, Default)]
pub struct McpConnectOptions {
    /// Attach the elicitation hook (accept with a schema-shaped scripted form).
    pub elicitation: bool,
}

/// Process-wide recorder behind [`RecordingHooks`].
///
/// Contract suites run one test binary at a time with `--test-threads=1`, so a shared recorder
/// lets a suite observe the calls made by the hooks [`connect`] attaches without threading a
/// handle through the gateway. Constructing any [`RecordingHooks`] reads the same records;
/// snapshot lengths before a step to isolate it.
#[derive(Debug, Default)]
struct Recorder {
    elicitations: Mutex<Vec<Value>>,
    samplings: Mutex<Vec<Value>>,
}

fn recorder() -> Arc<Recorder> {
    static RECORDER: std::sync::LazyLock<Arc<Recorder>> =
        std::sync::LazyLock::new(|| Arc::new(Recorder::default()));
    Arc::clone(&RECORDER)
}

/// Records every `elicitation/create` and `sampling/createMessage` request the server sends,
/// answering with a scripted form and a fixed completion.
#[derive(Debug, Clone)]
pub struct RecordingHooks {
    inner: Arc<Recorder>,
}

impl Default for RecordingHooks {
    fn default() -> Self {
        Self::new()
    }
}

impl RecordingHooks {
    /// Returns a handle to the process-wide recorder.
    #[must_use]
    pub fn new() -> Self {
        Self { inner: recorder() }
    }

    /// `params` of every recorded `elicitation/create`, in arrival order.
    #[must_use]
    pub fn elicitation_calls(&self) -> Vec<Value> {
        self.inner
            .elicitations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// `params` of every recorded `sampling/createMessage`, in arrival order.
    #[must_use]
    pub fn sampling_calls(&self) -> Vec<Value> {
        self.inner
            .samplings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait::async_trait]
impl McpElicitationHook for RecordingHooks {
    async fn elicit(&self, _server: &str, params: &Value) -> Result<Value, String> {
        self.inner
            .elicitations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(params.clone());
        Ok(scripted_elicitation(params))
    }
}

#[async_trait::async_trait]
impl McpSamplingHook for RecordingHooks {
    async fn sample(
        &self,
        _server: &str,
        _request_id: &Value,
        params: &Value,
    ) -> Result<Value, String> {
        self.inner
            .samplings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(params.clone());
        Ok(json!({
            "role": "assistant",
            "content": { "type": "text", "text": SAMPLING_TEXT },
            "model": "contract-model",
            "stopReason": "endTurn",
        }))
    }
}

/// Connects the real gateway to `server`, attaching [`RecordingHooks`].
///
/// Sampling is always enabled for the harness (the gateway's experimental flag and the per-server
/// `sampling` opt-in are part of [`server_config`]); elicitation follows
/// [`McpConnectOptions::elicitation`].
///
/// # Errors
/// Returns a message when the configuration cannot be built or the server did not complete the
/// gateway handshake.
pub async fn connect(
    server: &EverythingServer,
    options: McpConnectOptions,
) -> Result<ConfiguredMcpGateway, String> {
    #[derive(serde::Deserialize)]
    struct ConfigDoc {
        mcp_servers: IndexMap<String, McpServerConfig>,
    }
    let doc: ConfigDoc = serde_json::from_value(server_config(server))
        .map_err(|err| format!("invalid everything server config: {err}"))?;
    let (gateway, report) = ConfiguredMcpGateway::connect_all(
        &doc.mcp_servers,
        server._temp.path(),
        &AgentSettings::default(),
        true,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    if !report
        .connected_servers
        .iter()
        .any(|name| name == SERVER_NAME)
    {
        return Err(format!(
            "MCP `{SERVER_NAME}` did not connect (warnings: {:?})",
            report.warnings
        ));
    }

    let hooks = RecordingHooks::new();
    let sampling: Arc<dyn McpSamplingHook> = Arc::new(hooks.clone());
    let elicitation: Option<Arc<dyn McpElicitationHook>> = options
        .elicitation
        .then(|| Arc::new(hooks) as Arc<dyn McpElicitationHook>);
    gateway.set_server_hooks(Arc::new(McpServerHooks {
        sampling: Some(sampling),
        elicitation,
        progress: None,
    }));

    Arc::try_unwrap(gateway).map_err(|_| "MCP gateway still shared after connect".to_string())
}

fn spawn_stdio(
    mode: EverythingMode,
    version: String,
    temp: tempfile::TempDir,
) -> Result<EverythingServer, Unsupported> {
    let mut child = Command::new("npx")
        .args(npx_arguments(mode, &version))
        .current_dir(temp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| Unsupported {
            mode,
            reason: format!("cannot spawn npx: {err}"),
        })?;
    let stderr_tail = capture_stderr(child.stderr.take());
    let mut stdin = child.stdin.take().expect("stdio child stdin");
    let stdout = child.stdout.take().expect("stdio child stdout");

    let (lines_tx, lines_rx) = mpsc::channel::<std::io::Result<String>>();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            if lines_tx.send(line).is_err() {
                break;
            }
        }
    });

    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "tekvra-contract", "version": "0" },
        },
    });
    let write_result = writeln!(stdin, "{request}").and_then(|()| stdin.flush());

    let deadline = Instant::now() + SPAWN_TIMEOUT;
    let mut reply: Option<Value> = None;
    if write_result.is_ok() {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match lines_rx.recv_timeout(remaining) {
                Ok(Ok(line)) => {
                    let Ok(message) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    if message.get("id") == Some(&json!(1)) {
                        reply = Some(message);
                        break;
                    }
                }
                Ok(Err(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => break,
            }
        }
    }

    // The probe child has done its job; the gateway spawns its own stdio child.
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();

    let reply = match reply {
        Some(reply) => reply,
        None => {
            return Err(Unsupported {
                mode,
                reason: format!(
                    "no initialize reply within {}s{}",
                    SPAWN_TIMEOUT.as_secs(),
                    stderr_suffix(&stderr_tail)
                ),
            });
        }
    };
    if let Some(error) = reply.get("error").filter(|error| !error.is_null()) {
        return Err(Unsupported {
            mode,
            reason: format!("initialize failed: {error}{}", stderr_suffix(&stderr_tail)),
        });
    }
    let server_info = reply.get("result").cloned().unwrap_or(Value::Null);
    let protocol_version = server_info
        .get("protocolVersion")
        .and_then(Value::as_str)
        .map(str::to_string);

    Ok(EverythingServer {
        mode,
        version,
        server_info: Some(server_info),
        protocol_version,
        base_url: None,
        child: None,
        _temp: temp,
    })
}

fn spawn_http(
    mode: EverythingMode,
    version: String,
    temp: tempfile::TempDir,
) -> Result<EverythingServer, Unsupported> {
    let port = free_port().map_err(|err| Unsupported {
        mode,
        reason: format!("cannot reserve a loopback port: {err}"),
    })?;
    let mut child = Command::new("npx")
        .args(npx_arguments(mode, &version))
        .env("PORT", port.to_string())
        .env("HOST", "127.0.0.1")
        .current_dir(temp.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| Unsupported {
            mode,
            reason: format!("cannot spawn npx: {err}"),
        })?;
    let stderr_tail = capture_stderr(child.stderr.take());

    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let deadline = Instant::now() + SPAWN_TIMEOUT;
    let mut ready = false;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(Unsupported {
                mode,
                reason: format!(
                    "server exited during startup ({status}){}",
                    stderr_suffix(&stderr_tail)
                ),
            });
        }
        if TcpStream::connect_timeout(&address, Duration::from_millis(500)).is_ok() {
            ready = true;
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    if !ready {
        let _ = child.kill();
        let _ = child.wait();
        return Err(Unsupported {
            mode,
            reason: format!(
                "no listener on 127.0.0.1:{port} within {}s{}",
                SPAWN_TIMEOUT.as_secs(),
                stderr_suffix(&stderr_tail)
            ),
        });
    }

    let base_url = Url::parse(&format!("http://127.0.0.1:{port}/mcp"))
        .map_err(|err| Unsupported {
            mode,
            reason: format!("cannot build base URL: {err}"),
        })
        .inspect_err(|_| {
            let _ = child.kill();
            let _ = child.wait();
        })?;
    let protocol_version = {
        let probe_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(version) = http_protocol_version(port) {
                break Some(version);
            }
            if Instant::now() >= probe_deadline {
                break None;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    let server_info = protocol_version
        .as_ref()
        .map(|version| json!({ "protocolVersion": version }));

    Ok(EverythingServer {
        mode,
        version,
        server_info,
        protocol_version,
        base_url: Some(base_url),
        child: Some(child),
        _temp: temp,
    })
}

fn npx_arguments(mode: EverythingMode, version: &str) -> [String; 3] {
    [
        "-y".to_string(),
        format!("{SERVER_EVERYTHING_PACKAGE}@{version}"),
        mode.argv().to_string(),
    ]
}

fn free_port() -> std::io::Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    listener.local_addr().map(|addr| addr.port())
}

fn capture_stderr(stderr: Option<std::process::ChildStderr>) -> Arc<Mutex<String>> {
    let tail = Arc::new(Mutex::new(String::new()));
    let Some(stderr) = stderr else {
        return tail;
    };
    let sink = Arc::clone(&tail);
    std::thread::spawn(move || {
        let reader = BufReader::new(stderr);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            let mut guard = sink.lock().unwrap_or_else(PoisonError::into_inner);
            guard.push_str(&line);
            guard.push('\n');
            let len = guard.len();
            if len > MAX_STDERR {
                guard.drain(..len - MAX_STDERR);
            }
        }
    });
    tail
}

fn stderr_suffix(tail: &Arc<Mutex<String>>) -> String {
    let guard = tail.lock().unwrap_or_else(PoisonError::into_inner);
    let text = guard.trim();
    if text.is_empty() {
        String::new()
    } else {
        format!(" (stderr: {text})")
    }
}

/// One best-effort `initialize` POST used only to observe the negotiated protocol version.
fn http_protocol_version(port: u16) -> Option<String> {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "tekvra-contract", "version": "0" },
        },
    })
    .to_string();
    let request = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2)).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_secs(REQUEST_TIMEOUT.as_secs())))
        .ok()?;
    stream.write_all(request.as_bytes()).ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    if !response.starts_with("HTTP/1.1 200") && !response.starts_with("HTTP/1.0 200") {
        return None;
    }
    let marker = "\"protocolVersion\"";
    let start = response.find(marker)? + marker.len();
    let rest = response[start..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn scripted_elicitation(params: &Value) -> Value {
    let schema = params
        .get("requestedSchema")
        .cloned()
        .unwrap_or(Value::Null);
    json!({ "action": "accept", "content": value_for_schema(&schema) })
}

fn value_for_schema(schema: &Value) -> Value {
    if let Some(first) = schema
        .get("enum")
        .and_then(Value::as_array)
        .and_then(|options| options.first())
    {
        return first.clone();
    }
    match schema.get("type").and_then(Value::as_str) {
        Some("boolean") => Value::Bool(true),
        Some("integer" | "number") => json!(1),
        Some("array") => json!([]),
        Some("object") => {
            let mut map = serde_json::Map::new();
            if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
                for (key, property) in properties {
                    map.insert(key.clone(), value_for_schema(property));
                }
            }
            Value::Object(map)
        }
        _ => Value::String("contract".to_string()),
    }
}
