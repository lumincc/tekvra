//! Read-only language-server client: spawns servers over stdio JSON-RPC with `Content-Length`
//! framing, publishes `didOpen`/`didChange`, collects `publishDiagnostics` inside a bounded
//! quiet window (`lsp_diagnostics`), answers single feature requests (`lsp_request`), and shuts
//! down cleanly on drop.
//!
//! Servers run as **read-only guests**: no `didSave`, no formatting/write capability requests.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tekvra_config::LspServerConfig;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::Mutex;
use tokio::sync::oneshot;

use crate::ToolsError;

/// Silence window: diagnostics settle for this long before the collection returns.
const DIAGNOSTICS_QUIET_WINDOW: Duration = Duration::from_millis(500);
/// Hard cap on the whole wait regardless of arriving diagnostics.
const DIAGNOSTICS_HARD_CAP: Duration = Duration::from_secs(5);
/// Startup bound for spawn + `initialize` round trip.
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(5);
/// Budget for one feature request (`hover`, `definition`, …) however the server behaves.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// One published diagnostic (subset of the LSP shape we surface).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspDiagnostic {
    /// Absolute or workspace-relative file URI.
    pub uri: String,
    /// 1-based line (LSP ranges are 0-based; we convert).
    pub line: u32,
    /// 1-based column.
    pub column: u32,
    /// Severity name (`error`, `warning`, `info`, `hint`).
    pub severity: String,
    /// Diagnostic message.
    pub message: String,
}

struct LspServerHandle {
    child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
    diagnostics: Arc<Mutex<Vec<LspDiagnostic>>>,
    opened_uris: Mutex<Vec<String>>,
    next_id: AtomicU64,
    pending: Arc<std::sync::Mutex<BTreeMap<u64, oneshot::Sender<Value>>>>,
    _reader: tokio::task::JoinHandle<()>,
}

impl Drop for LspServerHandle {
    fn drop(&mut self) {
        // `shutdown` is best-effort; `start_kill` is synchronous and kill_on_drop reaps.
        // A stale already-exited child makes this return `Err`, which is fine here.
        let _ = self.child.start_kill();
    }
}

/// Session-scoped manager: one server process per `[lsp.<id>]` entry, reused across calls.
pub struct LspManager {
    configs: BTreeMap<String, LspServerConfig>,
    workspace_root: PathBuf,
    servers: Mutex<BTreeMap<String, Arc<LspServerHandle>>>,
}

impl std::fmt::Debug for LspManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LspManager")
            .field("servers", &self.configs.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl LspManager {
    /// Constructs a manager from trusted `[lsp.<id>]` configuration.
    #[must_use]
    pub fn new(configs: BTreeMap<String, LspServerConfig>, workspace_root: PathBuf) -> Self {
        Self {
            configs,
            workspace_root,
            servers: Mutex::new(BTreeMap::new()),
        }
    }

    /// Collects diagnostics for `file` from server `id` (empty id = first configured match).
    ///
    /// # Errors
    /// Returns bounded [`ToolsError`]s for missing configuration, extension mismatch,
    /// spawn failure, and initialize timeouts.
    pub async fn diagnostics(
        &self,
        server_id: &str,
        file: &Path,
    ) -> Result<Vec<LspDiagnostic>, ToolsError> {
        let (config_id, config) = self.server_for("lsp_diagnostics", server_id, file)?;

        let handle = self.get_or_spawn(&config_id, &config).await?;
        self.sync_document(&handle, file).await?;
        wait_for_diagnostics(&handle).await;
        let snapshot = {
            let guard = handle.diagnostics.lock().await;
            guard.clone()
        };
        Ok(snapshot)
    }

    /// Sends one feature request for `file` (`textDocument/hover`, `textDocument/definition`, …)
    /// after syncing the document, and returns the LSP `result`.
    ///
    /// # Errors
    /// Returns bounded [`ToolsError`]s for missing configuration, write failures, server error
    /// replies, a server that exits first, and requests that exceed [`REQUEST_TIMEOUT`].
    pub async fn request(
        &self,
        server_id: &str,
        file: &Path,
        method: &str,
        mut params: Value,
    ) -> Result<Value, ToolsError> {
        let (config_id, config) = self.server_for("lsp_request", server_id, file)?;
        let handle = self.get_or_spawn(&config_id, &config).await?;
        self.sync_document(&handle, file).await?;
        if !params.is_object() {
            params = json!({});
        }
        params["textDocument"] = json!({ "uri": path_to_uri(file) });
        let id = handle.next_id.fetch_add(1, Ordering::Relaxed);
        let frame = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.insert(id, tx);
        }
        write_frame(&handle.stdin, &frame, "lsp_request", method).await?;
        match tokio::time::timeout(REQUEST_TIMEOUT, rx).await {
            Ok(Ok(mut reply)) => {
                if let Some(error) = reply.get("error").filter(|e| !e.is_null()) {
                    return Err(ToolsError::CodeSandbox {
                        message: format!(
                            "`lsp_request`: `{method}` failed on server `{config_id}`: {}",
                            describe_lsp_error(error)
                        ),
                    });
                }
                Ok(reply
                    .get_mut("result")
                    .map(Value::take)
                    .unwrap_or(Value::Null))
            }
            Ok(Err(_)) => Err(ToolsError::CodeSandbox {
                message: format!(
                    "`lsp_request`: server `{config_id}` exited before answering `{method}`"
                ),
            }),
            Err(_) => Err(ToolsError::CodeSandbox {
                message: format!(
                    "`lsp_request`: `{method}` on server `{config_id}` timed out after {} s",
                    REQUEST_TIMEOUT.as_secs()
                ),
            }),
        }
    }

    /// Shuts down every live server (called on session teardown; `Drop` also kills children).
    pub async fn shutdown_all(&self) {
        let mut guard = self.servers.lock().await;
        guard.clear();
    }

    fn select_server(&self, server_id: &str, file: &Path) -> Option<(String, LspServerConfig)> {
        let extension = file
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if !server_id.is_empty() {
            let cfg = self.configs.get(server_id)?;
            if !cfg.languages.is_empty() && !cfg.languages.iter().any(|l| l == &extension) {
                return None;
            }
            return Some((server_id.to_string(), cfg.clone()));
        }
        // Auto-select: first entry whose `languages` list covers the extension.
        for (id, cfg) in &self.configs {
            if cfg.languages.is_empty() || cfg.languages.iter().any(|l| l == &extension) {
                return Some((id.clone(), cfg.clone()));
            }
        }
        None
    }

    fn server_for(
        &self,
        tool: &str,
        server_id: &str,
        file: &Path,
    ) -> Result<(String, LspServerConfig), ToolsError> {
        self.select_server(server_id, file).ok_or_else(|| {
            ToolsError::invalid(format!(
                "`{tool}`: no language server configured for `{}` (checked `{server_id}`)",
                file.display()
            ))
        })
    }

    async fn get_or_spawn(
        &self,
        config_id: &str,
        config: &LspServerConfig,
    ) -> Result<Arc<LspServerHandle>, ToolsError> {
        {
            let guard = self.servers.lock().await;
            if let Some(existing) = guard.get(config_id) {
                return Ok(Arc::clone(existing));
            }
        }
        let executable = config
            .command
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                ToolsError::invalid(format!(
                    "`lsp_diagnostics`: server `{config_id}` has no `command` configured"
                ))
            })?;

        let mut cmd = Command::new(executable);
        cmd.args(&config.args)
            .current_dir(&self.workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| ToolsError::CodeSandbox {
            message: format!(
                "`lsp_diagnostics`: failed to start server `{config_id}` (`{executable}`): {e}"
            ),
        })?;
        let stdin = child.stdin.take().ok_or_else(|| ToolsError::CodeSandbox {
            message: format!("`lsp_diagnostics`: server `{config_id}` missing stdin"),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| ToolsError::CodeSandbox {
            message: format!("`lsp_diagnostics`: server `{config_id}` missing stdout"),
        })?;

        let stdin = Arc::new(Mutex::new(stdin));
        let diagnostics = Arc::new(Mutex::new(Vec::<LspDiagnostic>::new()));
        let pending: Arc<std::sync::Mutex<BTreeMap<u64, oneshot::Sender<Value>>>> =
            Arc::new(std::sync::Mutex::new(BTreeMap::new()));

        // Framing reader: Content-Length headers + JSON body.
        let reader_diag = Arc::clone(&diagnostics);
        let reader_pending = Arc::clone(&pending);
        let reader_stdin = Arc::clone(&stdin);
        let reader = tokio::spawn(async move {
            let out = BufReader::new(stdout);
            read_frames(out, &reader_diag, &reader_pending, &reader_stdin).await;
            // The server is gone: every waiter fails at once instead of timing out.
            reader_pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
        });

        /// Reads framed messages until the server's stdout closes: files diagnostics, answers
        /// server→client requests, and routes responses to their waiters.
        async fn read_frames(
            mut out: BufReader<tokio::process::ChildStdout>,
            reader_diag: &Arc<Mutex<Vec<LspDiagnostic>>>,
            reader_pending: &Arc<std::sync::Mutex<BTreeMap<u64, oneshot::Sender<Value>>>>,
            reader_stdin: &Arc<Mutex<ChildStdin>>,
        ) {
            loop {
                let mut content_length: Option<usize> = None;
                // Headers end at a blank line.
                loop {
                    let mut line = String::new();
                    match out.read_line(&mut line).await {
                        Ok(0) | Err(_) => return,
                        Ok(_) => {}
                    }
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some(v) = trimmed
                        .to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                    {
                        content_length = Some(v);
                    }
                }
                let Some(len) = content_length else { return };
                let mut buf = vec![0_u8; len];
                if out.read_exact(&mut buf).await.is_err() {
                    return;
                }
                let Ok(msg) = serde_json::from_slice::<Value>(&buf) else {
                    continue;
                };
                if msg.get("method").and_then(Value::as_str)
                    == Some("textDocument/publishDiagnostics")
                {
                    let uri = msg
                        .pointer("/params/uri")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let items = msg
                        .pointer("/params/diagnostics")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let mut guard = reader_diag.lock().await;
                    guard.retain(|d| d.uri != uri);
                    for item in items {
                        let line = item
                            .pointer("/range/start/line")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let column = item
                            .pointer("/range/start/character")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let severity = match item.get("severity").and_then(Value::as_u64) {
                            Some(1) => "error",
                            Some(2) => "warning",
                            Some(3) => "info",
                            Some(4) => "hint",
                            _ => "info",
                        };
                        guard.push(LspDiagnostic {
                            uri: uri.clone(),
                            line: line.saturating_add(1) as u32,
                            column: column.saturating_add(1) as u32,
                            severity: severity.to_string(),
                            message: item
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        });
                    }
                    continue;
                }
                let Some(id) = msg.get("id").cloned() else {
                    continue;
                };
                // Server→client request (`workspace/configuration`, `client/registerCapability`,
                // …): answer `null` — one `null` per item for `workspace/configuration` — so a
                // server that waits for the answer keeps serving feature requests. Replies are
                // best-effort on their own task so the reader never blocks on a dead pipe.
                if let Some(method) = msg.get("method").and_then(Value::as_str) {
                    let result = match method {
                        "workspace/configuration" => {
                            let items = msg
                                .pointer("/params/items")
                                .and_then(Value::as_array)
                                .map_or(1, Vec::len);
                            Value::Array(vec![Value::Null; items])
                        }
                        _ => Value::Null,
                    };
                    let stdin = Arc::clone(reader_stdin);
                    tokio::spawn(async move {
                        let _ = write_frame(
                            &stdin,
                            &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                            "lsp",
                            "server request reply",
                        )
                        .await;
                    });
                    continue;
                }
                // Response to one of our requests.
                if let Some(id) = id.as_u64() {
                    let tx = {
                        let mut guard = reader_pending
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        guard.remove(&id)
                    };
                    if let Some(tx) = tx {
                        let _ = tx.send(msg);
                    }
                }
            }
        }

        let handle = Arc::new(LspServerHandle {
            child,
            stdin: Arc::clone(&stdin),
            diagnostics,
            opened_uris: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(1),
            pending,
            _reader: reader,
        });
        Self::initialize_handle(
            &stdin,
            &handle.pending,
            &handle.next_id,
            &self.workspace_root,
        )
        .await?;

        let mut guard = self.servers.lock().await;
        guard.insert(config_id.to_string(), Arc::clone(&handle));
        Ok(handle)
    }

    /// Sends `initialize` + `initialized` (once per server process).
    async fn initialize_handle(
        stdin: &Arc<Mutex<ChildStdin>>,
        pending: &Arc<std::sync::Mutex<BTreeMap<u64, oneshot::Sender<Value>>>>,
        next_id: &AtomicU64,
        workspace_root: &Path,
    ) -> Result<(), ToolsError> {
        let id = next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.insert(id, tx);
        }
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": {
                "processId": std::process::id(),
                "rootUri": path_to_uri(workspace_root),
                "capabilities": {
                    "textDocument": {
                        "hover": { "contentFormat": ["markdown", "plaintext"] },
                        "definition": {},
                        "references": {},
                        "documentSymbol": { "hierarchicalDocumentSymbolSupport": true },
                        "completion": {
                            "completionItem": { "documentationFormat": ["markdown", "plaintext"] }
                        },
                        "codeAction": {}
                    }
                },
            }
        });
        // A server that exits before reading `initialize` fails the write (broken pipe);
        // one that reads it and dies without replying only fails the reply. Both are the
        // same bounded startup failure, with the write error kept as detail.
        let reply = match write_frame(stdin, &msg, "lsp_diagnostics", "initialize").await {
            Ok(()) => tokio::time::timeout(INITIALIZE_TIMEOUT, rx).await.ok(),
            Err(e) => {
                let text = e.to_string();
                let detail = text.strip_prefix("`lsp_diagnostics`: ").unwrap_or(&text);
                return Err(ToolsError::CodeSandbox {
                    message: format!(
                        "`lsp_diagnostics`: initialize failed or timed out ({detail})"
                    ),
                });
            }
        };
        if !matches!(reply, Some(Ok(_))) {
            return Err(ToolsError::CodeSandbox {
                message: "`lsp_diagnostics`: initialize failed or timed out".to_string(),
            });
        }
        write_frame(
            stdin,
            &json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
            "lsp_diagnostics",
            "initialized",
        )
        .await
    }

    async fn sync_document(
        &self,
        handle: &Arc<LspServerHandle>,
        file: &Path,
    ) -> Result<(), ToolsError> {
        let text = tokio::fs::read_to_string(file)
            .await
            .map_err(|e| ToolsError::CodeSandbox {
                message: format!("`lsp_diagnostics`: cannot read `{}`: {e}", file.display()),
            })?;
        let uri = path_to_uri(file);
        let language_id = file
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("text")
            .to_string();
        let mut opened = handle.opened_uris.lock().await;
        if opened.iter().any(|u| u == &uri) {
            write_frame(
                &handle.stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "textDocument/didChange",
                    "params": {
                        "textDocument": { "uri": uri, "version": 2 },
                        "contentChanges": [ { "text": text } ]
                    }
                }),
                "lsp_diagnostics",
                "didChange",
            )
            .await?;
        } else {
            write_frame(
                &handle.stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "textDocument/didOpen",
                    "params": {
                        "textDocument": {
                            "uri": uri,
                            "languageId": language_id,
                            "version": 1,
                            "text": text
                        }
                    }
                }),
                "lsp_diagnostics",
                "didOpen",
            )
            .await?;
            opened.push(uri);
        }
        Ok(())
    }
}

/// Quiet window: let `publishDiagnostics` settle, bounded by the hard cap.
async fn wait_for_diagnostics(handle: &Arc<LspServerHandle>) {
    let deadline = tokio::time::Instant::now() + DIAGNOSTICS_HARD_CAP;
    let mut previous = {
        let guard = handle.diagnostics.lock().await;
        guard.len()
    };
    loop {
        tokio::time::sleep(DIAGNOSTICS_QUIET_WINDOW).await;
        let now = {
            let guard = handle.diagnostics.lock().await;
            guard.len()
        };
        if now == previous || tokio::time::Instant::now() >= deadline {
            break;
        }
        previous = now;
    }
}

fn path_to_uri(path: &Path) -> String {
    format!("file://{}", path.display())
}

fn frame_message(msg: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(msg).unwrap_or_default();
    let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    out.extend_from_slice(&body);
    out
}

async fn write_frame(
    stdin: &Arc<Mutex<ChildStdin>>,
    msg: &Value,
    tool: &str,
    method: &str,
) -> Result<(), ToolsError> {
    let framed = frame_message(msg);
    let mut guard = stdin.lock().await;
    guard
        .write_all(&framed)
        .await
        .map_err(|e| ToolsError::CodeSandbox {
            message: format!("`{tool}`: stdin write failed on `{method}`: {e}"),
        })?;
    guard.flush().await.map_err(|e| ToolsError::CodeSandbox {
        message: format!("`{tool}`: stdin flush failed on `{method}`: {e}"),
    })?;
    Ok(())
}

fn describe_lsp_error(error: &Value) -> String {
    let fallback = error.to_string();
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or(fallback.as_str());
    match error.get("code").and_then(Value::as_i64) {
        Some(code) => format!("{message} (code {code})"),
        None => message.to_string(),
    }
}

/// `lsp_request` actions: tool argument → (LSP method, needs a position, takes a range).
const FEATURE_ACTIONS: &[(&str, &str, bool, bool)] = &[
    ("hover", "textDocument/hover", true, false),
    ("definition", "textDocument/definition", true, false),
    ("declaration", "textDocument/declaration", true, false),
    ("typeDefinition", "textDocument/typeDefinition", true, false),
    ("implementation", "textDocument/implementation", true, false),
    ("references", "textDocument/references", true, false),
    (
        "documentSymbol",
        "textDocument/documentSymbol",
        false,
        false,
    ),
    ("completion", "textDocument/completion", true, false),
    ("codeAction", "textDocument/codeAction", true, true),
];

/// Most items an action lists before a `… N more` trailer.
const FEATURE_LIST_CAP: usize = 50;

/// Builds the LSP method and params for an `lsp_request` action from the tool arguments.
/// Tool positions are 1-based (`line`, `column`, UTF-16 code units); the params are 0-based.
///
/// # Errors
/// Returns [`ToolsError::invalid`] for unknown actions, missing positions, and non-positive
/// numbers.
pub(crate) fn build_feature_request(
    action: &str,
    args: &Value,
) -> Result<(&'static str, Value), ToolsError> {
    let invalid = |message: String| ToolsError::invalid(format!("`lsp_request`: {message}"));
    let Some((method, positional, ranged)) = FEATURE_ACTIONS
        .iter()
        .find(|(name, ..)| *name == action)
        .map(|&(_, method, positional, ranged)| (method, positional, ranged))
    else {
        let names = FEATURE_ACTIONS
            .iter()
            .map(|(name, ..)| *name)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(invalid(format!(
            "unknown action `{action}` (expected one of {names})"
        )));
    };
    let mut params = json!({});
    if positional {
        let number = |key: &str| -> Result<u64, ToolsError> {
            args.get(key)
                .and_then(Value::as_u64)
                .filter(|n| *n >= 1)
                .ok_or_else(|| invalid(format!("`{key}` must be an integer >= 1")))
        };
        let line = number("line")?;
        let column = number("column")?;
        let start = json!({ "line": line - 1, "character": column - 1 });
        if ranged {
            let end = match (args.get("end_line"), args.get("end_column")) {
                (None, None) => start.clone(),
                (Some(_), Some(_)) => json!({
                    "line": number("end_line")? - 1,
                    "character": number("end_column")? - 1,
                }),
                _ => {
                    return Err(invalid(
                        "`end_line` and `end_column` go together".to_string(),
                    ));
                }
            };
            params["range"] = json!({ "start": start, "end": end });
            params["context"] = json!({ "diagnostics": [] });
        } else {
            params["position"] = start;
            if action == "references" {
                params["context"] = json!({ "includeDeclaration": true });
            }
        }
    }
    Ok((method, params))
}

/// Renders an LSP `result` for a `lsp_request` action as plain text: 1-based positions, paths
/// relative to `workspace_root` when inside it (absolute otherwise), lists capped at
/// [`FEATURE_LIST_CAP`]. `display_path` is the tool's `path` argument and `args` the raw
/// arguments (for the "nothing found" anchors).
pub(crate) fn format_feature_result(
    action: &str,
    result: &Value,
    workspace_root: &Path,
    display_path: &str,
    args: &Value,
) -> String {
    let anchor = format!(
        "{display_path}:{}:{}",
        args.get("line").and_then(Value::as_u64).unwrap_or(1),
        args.get("column").and_then(Value::as_u64).unwrap_or(1)
    );
    match action {
        "hover" => {
            hover_text(result).unwrap_or_else(|| format!("No hover information at {anchor}."))
        }
        "definition" | "declaration" | "typeDefinition" | "implementation" | "references" => {
            let lines = locations(result)
                .iter()
                .map(|loc| format_location(loc, workspace_root))
                .collect::<Vec<_>>();
            if lines.is_empty() {
                format!("No {action} results at {anchor}.")
            } else {
                lines.join("\n")
            }
        }
        "documentSymbol" => {
            let mut out = Vec::new();
            for symbol in result.as_array().map_or(&[][..], Vec::as_slice) {
                symbol_lines(symbol, workspace_root, display_path, 0, &mut out);
            }
            if out.is_empty() {
                "No symbols.".to_string()
            } else {
                out.join("\n")
            }
        }
        "completion" => {
            let items = completion_items(result);
            let mut lines: Vec<String> = items
                .iter()
                .take(FEATURE_LIST_CAP)
                .map(|item| {
                    let mut line = item
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if let Some(kind) = item.get("kind").and_then(Value::as_u64) {
                        line.push_str(&format!(" — {}", completion_kind_name(kind)));
                    }
                    if let Some(detail) = item.get("detail").and_then(Value::as_str)
                        && !detail.is_empty()
                    {
                        line.push_str(&format!(" — {detail}"));
                    }
                    line
                })
                .collect();
            if items.len() > FEATURE_LIST_CAP {
                lines.push(format!("… {} more", items.len() - FEATURE_LIST_CAP));
            }
            if lines.is_empty() {
                format!("No completions at {anchor}.")
            } else {
                lines.join("\n")
            }
        }
        "codeAction" => {
            let mut lines: Vec<String> = result
                .as_array()
                .map_or(&[][..], Vec::as_slice)
                .iter()
                .take(FEATURE_LIST_CAP)
                .map(|item| {
                    let title = item
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if let Some(command) = item.get("command").and_then(Value::as_str) {
                        return format!("command: {title} ({command})");
                    }
                    let mut line = format!(
                        "{}: {title}",
                        item.get("kind")
                            .and_then(Value::as_str)
                            .filter(|k| !k.is_empty())
                            .unwrap_or("-")
                    );
                    if item.get("edit").is_some_and(Value::is_object) {
                        line.push_str(" [edit]");
                    }
                    if let Some(command) = item
                        .get("command")
                        .and_then(|c| c.get("title"))
                        .and_then(Value::as_str)
                    {
                        line.push_str(&format!(" [command: {command}]"));
                    }
                    line
                })
                .collect();
            if let Some(extra) = result
                .as_array()
                .map(|items| items.len().saturating_sub(FEATURE_LIST_CAP))
                .filter(|extra| *extra > 0)
            {
                lines.push(format!("… {extra} more"));
            }
            if lines.is_empty() {
                format!("No code actions at {anchor}.")
            } else {
                lines.join("\n")
            }
        }
        _ => format!("No {action} results at {anchor}."),
    }
}

fn hover_text(result: &Value) -> Option<String> {
    let contents = result.get("contents")?;
    let pieces: Vec<String> = match contents {
        Value::String(s) => vec![s.clone()],
        Value::Array(items) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(s) => Some(s.clone()),
                Value::Object(_) => item
                    .get("value")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                _ => None,
            })
            .collect(),
        Value::Object(_) => vec![
            contents
                .get("value")
                .and_then(Value::as_str)
                .map(str::to_string)?,
        ],
        _ => return None,
    };
    let text = pieces
        .into_iter()
        .filter(|p| !p.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    (!text.is_empty()).then_some(text)
}

fn locations(result: &Value) -> Vec<&Value> {
    match result {
        Value::Array(items) => items.iter().collect(),
        Value::Object(_) => vec![result],
        _ => Vec::new(),
    }
}

/// Formats a `Location` or `LocationLink` as `path:line:col` (1-based).
fn format_location(loc: &Value, workspace_root: &Path) -> String {
    let (uri, start) = match (
        loc.get("targetUri").and_then(Value::as_str),
        loc.pointer("/targetRange/start"),
    ) {
        (Some(uri), Some(start)) => (uri, start),
        _ => (
            loc.get("uri").and_then(Value::as_str).unwrap_or_default(),
            loc.pointer("/range/start").unwrap_or(loc),
        ),
    };
    format!(
        "{}:{}:{}",
        uri_to_path(uri, workspace_root),
        start.get("line").and_then(Value::as_u64).unwrap_or(0) + 1,
        start.get("character").and_then(Value::as_u64).unwrap_or(0) + 1
    )
}

/// `file://` URIs become paths (workspace-relative when inside the workspace); anything else is
/// printed verbatim. Windows file URIs (`file:///C:/…`) drop the slash before the drive letter,
/// and both sides are compared without the `\\?\` verbatim prefix and with native separators, so a
/// canonicalized workspace root matches what servers echo back.
fn uri_to_path(uri: &str, workspace_root: &Path) -> String {
    let Some(raw) = uri.strip_prefix("file://") else {
        return uri.to_string();
    };
    let decoded = percent_decode(raw);
    let decoded = decoded
        .strip_prefix('/')
        .filter(|rest| is_drive_letter(rest))
        .map_or(decoded.as_str(), |_| &decoded[1..]);
    let native = native_separators(strip_verbatim(decoded));
    let path = Path::new(native.as_ref());
    let root = workspace_root.to_string_lossy();
    let native_root = native_separators(strip_verbatim(&root));
    match path.strip_prefix(native_root.as_ref()) {
        Ok(relative) => relative.display().to_string(),
        Err(_) => path.display().to_string(),
    }
}

/// `C:` / `c:` — the drive designator that follows the extra slash in `file:///C:/…`.
fn is_drive_letter(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Drops the `\\?\` verbatim prefix from a drive path (`\\?\C:\…` → `C:\…`) so canonicalized and
/// URI-derived paths compare equal; anything else is returned unchanged.
fn strip_verbatim(path: &str) -> &str {
    path.strip_prefix(r"\\?\")
        .filter(|rest| is_drive_letter(rest))
        .unwrap_or(path)
}

/// `/` is already the separator on Unix; Windows (including `\\?\` verbatim paths, where only
/// `\` separates components) needs it converted.
fn native_separators(path: &str) -> Cow<'_, str> {
    if std::path::MAIN_SEPARATOR == '/' || !path.contains('/') {
        Cow::Borrowed(path)
    } else {
        Cow::Owned(path.replace('/', "\\"))
    }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Some(byte) = std::str::from_utf8(&bytes[i + 1..i + 3])
                .ok()
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn symbol_lines(
    symbol: &Value,
    workspace_root: &Path,
    display_path: &str,
    depth: usize,
    out: &mut Vec<String>,
) {
    let name = symbol
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let kind = symbol
        .get("kind")
        .and_then(Value::as_u64)
        .map_or("-", symbol_kind_name);
    // `DocumentSymbol` carries only a range (same file); `SymbolInformation` a full location.
    let place = match symbol.get("location") {
        Some(location) => format_location(location, workspace_root),
        None => {
            let start = symbol
                .pointer("/selectionRange/start")
                .or_else(|| symbol.pointer("/range/start"))
                .unwrap_or(symbol);
            format!(
                "{display_path}:{}:{}",
                start.get("line").and_then(Value::as_u64).unwrap_or(0) + 1,
                start.get("character").and_then(Value::as_u64).unwrap_or(0) + 1
            )
        }
    };
    out.push(format!("{}{kind} {name} {place}", "  ".repeat(depth)));
    for child in symbol
        .get("children")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
    {
        symbol_lines(child, workspace_root, display_path, depth + 1, out);
    }
}

fn completion_items(result: &Value) -> Vec<Value> {
    match result {
        Value::Array(items) => items.clone(),
        Value::Object(_) => result
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn symbol_kind_name(kind: u64) -> &'static str {
    [
        "File",
        "Module",
        "Namespace",
        "Package",
        "Class",
        "Method",
        "Property",
        "Field",
        "Constructor",
        "Enum",
        "Interface",
        "Function",
        "Variable",
        "Constant",
        "String",
        "Number",
        "Boolean",
        "Array",
        "Object",
        "Key",
        "Null",
        "EnumMember",
        "Struct",
        "Event",
        "Operator",
        "TypeParameter",
    ]
    .get(kind.saturating_sub(1) as usize)
    .copied()
    .unwrap_or("Unknown")
}

fn completion_kind_name(kind: u64) -> &'static str {
    [
        "Text",
        "Method",
        "Function",
        "Constructor",
        "Field",
        "Variable",
        "Class",
        "Interface",
        "Module",
        "Property",
        "Unit",
        "Value",
        "Enum",
        "Keyword",
        "Snippet",
        "Color",
        "File",
        "Reference",
        "Folder",
        "EnumMember",
        "Constant",
        "Struct",
        "Event",
        "Operator",
        "TypeParameter",
    ]
    .get(kind.saturating_sub(1) as usize)
    .copied()
    .unwrap_or("Unknown")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The product prints native separators; build the expectation the same way.
    fn native(path: &str) -> String {
        path.replace('/', std::path::MAIN_SEPARATOR_STR)
    }

    #[test]
    fn uri_to_path_strips_workspace_root_and_decodes_percent_escapes() {
        let root = Path::new("/tekvra-root/repo");
        assert_eq!(
            uri_to_path("file:///tekvra-root/repo/src/a%20b.rs", root),
            native("src/a b.rs")
        );
        // Outside the workspace: the whole path, never the bare URI.
        assert_eq!(
            uri_to_path("file:///usr/lib/rust/stdlib.rs", root),
            native("/usr/lib/rust/stdlib.rs")
        );
        // Not a `file://` URI: verbatim.
        assert_eq!(
            uri_to_path("untitled:Untitled-1", root),
            "untitled:Untitled-1"
        );
        // Only a drive letter after `file:///` loses its leading slash.
        assert!(is_drive_letter("C:/x"));
        assert!(!is_drive_letter("home/x"));
        assert!(!is_drive_letter("C"));
    }
}
