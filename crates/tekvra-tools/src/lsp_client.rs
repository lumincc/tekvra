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
        params: Value,
    ) -> Result<Value, ToolsError> {
        self.request_as("lsp_request", server_id, file, method, params, true)
            .await
    }

    /// Sends one request on `file`'s server, syncing the document first; `tool` names the caller
    /// in every error. `document` attaches the file as `textDocument` (workspace-level requests
    /// and follow-ups carrying their own item skip it).
    async fn request_as(
        &self,
        tool: &'static str,
        server_id: &str,
        file: &Path,
        method: &str,
        mut params: Value,
        document: bool,
    ) -> Result<Value, ToolsError> {
        let (config_id, config) = self.server_for(tool, server_id, file)?;
        let handle = self.get_or_spawn(&config_id, &config).await?;
        self.sync_document(&handle, file).await?;
        if !params.is_object() {
            params = json!({});
        }
        if document {
            params["textDocument"] = json!({ "uri": path_to_uri(file) });
        }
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
        write_frame(&handle.stdin, &frame, tool, method).await?;
        match tokio::time::timeout(REQUEST_TIMEOUT, rx).await {
            Ok(Ok(mut reply)) => {
                if let Some(error) = reply.get("error").filter(|e| !e.is_null()) {
                    return Err(ToolsError::CodeSandbox {
                        message: format!(
                            "`{tool}`: `{method}` failed on server `{config_id}`: {}",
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
                    "`{tool}`: server `{config_id}` exited before answering `{method}`"
                ),
            }),
            Err(_) => Err(ToolsError::CodeSandbox {
                message: format!(
                    "`{tool}`: `{method}` on server `{config_id}` timed out after {} s",
                    REQUEST_TIMEOUT.as_secs()
                ),
            }),
        }
    }

    /// Runs an `lsp_request` feature — one request, or the two-step call hierarchy and completion
    /// resolution — and returns the value `format_feature_result` renders.
    ///
    /// # Errors
    /// Returns the bounded [`ToolsError`]s of [`Self::request`], plus a position with no call
    /// hierarchy item and an out-of-range completion `index`.
    pub(crate) async fn feature(
        &self,
        server_id: &str,
        file: &Path,
        request: &FeatureRequest,
    ) -> Result<Value, ToolsError> {
        let invalid = |message: String| ToolsError::invalid(format!("`lsp_request`: {message}"));
        let first = self
            .request_as(
                "lsp_request",
                server_id,
                file,
                request.method,
                request.params.clone(),
                !request.workspace_level,
            )
            .await?;
        match request.steps {
            FeatureSteps::Single | FeatureSteps::Query => Ok(first),
            FeatureSteps::CallHierarchy => {
                let Some(item) = first
                    .as_array()
                    .and_then(|items| items.first())
                    .filter(|item| item.is_object())
                else {
                    let (line, column) = (
                        request
                            .params
                            .pointer("/position/line")
                            .and_then(Value::as_u64)
                            .unwrap_or(0)
                            + 1,
                        request
                            .params
                            .pointer("/position/character")
                            .and_then(Value::as_u64)
                            .unwrap_or(0)
                            + 1,
                    );
                    return Err(invalid(format!(
                        "no call hierarchy item at `{}:{line}:{column}`",
                        workspace_relative(file, &self.workspace_root).display()
                    )));
                };
                let incoming = request.direction == Some("incoming");
                let method = if incoming {
                    "callHierarchy/incomingCalls"
                } else {
                    "callHierarchy/outgoingCalls"
                };
                let calls = self
                    .request_as(
                        "lsp_request",
                        server_id,
                        file,
                        method,
                        json!({ "item": item }),
                        false,
                    )
                    .await?;
                let side = if incoming { "from" } else { "to" };
                Ok(Value::Array(
                    calls
                        .as_array()
                        .map(|calls| {
                            calls
                                .iter()
                                .filter_map(|call| call.get(side).cloned())
                                .collect()
                        })
                        .unwrap_or_default(),
                ))
            }
            FeatureSteps::ResolveCompletion => {
                let items = completion_items(&first);
                let index = request.index.unwrap_or(0);
                let Some(item) = items.get(index) else {
                    return Err(invalid(format!(
                        "`completion` returned {} items; `index` {index} is out of range",
                        items.len()
                    )));
                };
                self.request_as(
                    "lsp_request",
                    server_id,
                    file,
                    "completionItem/resolve",
                    item.clone(),
                    false,
                )
                .await
            }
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

impl LspManager {
    /// Runs the read-only server request behind `lsp_apply` and converts the reply into text
    /// edits per existing workspace file; nothing is written.
    ///
    /// # Errors
    /// Returns bounded [`ToolsError`]s for transport failures, missing or out-of-range results,
    /// file operations or targets outside the workspace in a `WorkspaceEdit`, and plans above
    /// [`MAX_APPLY_FILES`].
    pub async fn plan_apply(
        &self,
        server_id: &str,
        file: &Path,
        request: &ApplyRequest,
    ) -> Result<ApplyPlan, ToolsError> {
        let (method, params): (&str, Value) = match request {
            ApplyRequest::CodeAction { start, end, .. } => (
                "textDocument/codeAction",
                json!({
                    "range": { "start": start, "end": end },
                    "context": { "diagnostics": [] },
                }),
            ),
            ApplyRequest::Rename { position, new_name } => (
                "textDocument/rename",
                json!({ "position": position, "newName": new_name }),
            ),
            ApplyRequest::Format {
                tab_size,
                insert_spaces,
            } => {
                let text = tokio::fs::read_to_string(file)
                    .await
                    .map_err(|e| apply_invalid(format!("cannot read `{}`: {e}", file.display())))?;
                let (inferred_size, inferred_spaces) = detect_format_options(&text);
                (
                    "textDocument/formatting",
                    json!({ "options": {
                        "tabSize": tab_size.unwrap_or(inferred_size),
                        "insertSpaces": insert_spaces.unwrap_or(inferred_spaces),
                    } }),
                )
            }
        };
        let result = self
            .request_as("lsp_apply", server_id, file, method, params, true)
            .await?;
        match request {
            ApplyRequest::CodeAction { index, .. } => {
                let Some(actions) = result.as_array() else {
                    return Err(apply_invalid(format!(
                        "`codeAction` returned no action list ({})",
                        describe_json_shape(&result)
                    )));
                };
                let Some(action) = actions.get(*index) else {
                    return Err(apply_invalid(format!(
                        "`codeAction` returned {} actions; `index` {index} is out of range",
                        actions.len()
                    )));
                };
                let title = action
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("untitled");
                if let Some(edit) = action.get("edit").filter(|e| !e.is_null()) {
                    return workspace_edit_to_plan(edit, &self.workspace_root);
                }
                let command = action
                    .get("command")
                    .and_then(|command| {
                        command
                            .get("title")
                            .and_then(Value::as_str)
                            .or_else(|| command.as_str())
                    })
                    .unwrap_or("unknown");
                Err(apply_invalid(format!(
                    "code action {index} (`{title}`) only offers the command `{command}`; `lsp_apply` never runs commands"
                )))
            }
            ApplyRequest::Rename { position, .. } => {
                if result.is_null() {
                    return Ok(ApplyPlan::NoChanges(format!(
                        "nothing to rename at {}:{}",
                        position.line + 1,
                        position.character + 1
                    )));
                }
                workspace_edit_to_plan(&result, &self.workspace_root)
            }
            ApplyRequest::Format { .. } => {
                // The LSP allows `TextEdit[] | null`; `null` means the server needs no edits.
                if result.is_null() {
                    return Ok(ApplyPlan::NoChanges(
                        "the file is already formatted".to_string(),
                    ));
                }
                let Some(edits) = result.as_array() else {
                    return Err(apply_invalid(
                        "`formatting` returned no edit list".to_string(),
                    ));
                };
                if edits.is_empty() {
                    return Ok(ApplyPlan::NoChanges(
                        "the file is already formatted".to_string(),
                    ));
                }
                let edits = edits
                    .iter()
                    .map(parse_text_edit)
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(ApplyPlan::Files(vec![FileEdits {
                    path: workspace_relative(file, &self.workspace_root),
                    edits,
                }]))
            }
        }
    }
}

/// Write-side request planned by `lsp_apply` (positions are 0-based, UTF-16 code units).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyRequest {
    /// `textDocument/codeAction` over a range; the edit of the `index`-th listed action applies.
    CodeAction {
        /// Range start.
        start: LspPosition,
        /// Range end.
        end: LspPosition,
        /// Index into the `codeAction` list `lsp_request` shows for the same range.
        index: usize,
    },
    /// `textDocument/rename` at a position.
    Rename {
        /// Where the symbol sits.
        position: LspPosition,
        /// The new name.
        new_name: String,
    },
    /// `textDocument/formatting`; `None` options are inferred from the document.
    Format {
        /// Tab size, when overridden.
        tab_size: Option<u32>,
        /// Whether indentation uses spaces, when overridden.
        insert_spaces: Option<bool>,
    },
}

/// 0-based LSP position (`character` counts UTF-16 code units).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct LspPosition {
    /// 0-based line.
    pub line: u64,
    /// 0-based column in UTF-16 code units.
    pub character: u64,
}

/// One LSP `TextEdit`: a half-open range and the text replacing it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspTextEdit {
    /// Range start.
    pub start: LspPosition,
    /// Range end.
    pub end: LspPosition,
    /// Replacement text.
    pub new_text: String,
}

/// Text edits for one existing workspace file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEdits {
    /// Path relative to the workspace root.
    pub path: PathBuf,
    /// Edits to apply together.
    pub edits: Vec<LspTextEdit>,
}

/// Outcome of planning an `lsp_apply` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyPlan {
    /// The server produced nothing to write, with the reason.
    NoChanges(String),
    /// Text edits per file, to be authorized and written.
    Files(Vec<FileEdits>),
}

/// Upper bound on the files one `lsp_apply` call may rewrite.
pub const MAX_APPLY_FILES: usize = 32;

/// `lsp_apply` argument error.
fn apply_invalid(message: String) -> ToolsError {
    ToolsError::invalid(format!("`lsp_apply`: {message}"))
}

/// Builds the write-side request from `lsp_apply` arguments (1-based positions in).
///
/// # Errors
/// Returns [`ToolsError::InvalidInput`] for an unknown action or missing/invalid positions,
/// `index`, `new_name`, or formatting overrides.
pub(crate) fn build_apply_request(action: &str, args: &Value) -> Result<ApplyRequest, ToolsError> {
    let number = |key: &str| -> Result<u64, ToolsError> {
        args.get(key)
            .and_then(Value::as_u64)
            .filter(|n| *n >= 1)
            .ok_or_else(|| apply_invalid(format!("`{key}` must be an integer >= 1")))
    };
    let position = |line_key: &str, column_key: &str| -> Result<LspPosition, ToolsError> {
        Ok(LspPosition {
            line: number(line_key)? - 1,
            character: number(column_key)? - 1,
        })
    };
    match action {
        "codeAction" => {
            let start = position("line", "column")?;
            let end = match (args.get("end_line"), args.get("end_column")) {
                (None, None) => start,
                (Some(_), Some(_)) => position("end_line", "end_column")?,
                _ => {
                    return Err(apply_invalid(
                        "`end_line` and `end_column` go together".to_string(),
                    ));
                }
            };
            let index = args.get("index").and_then(Value::as_u64).ok_or_else(|| {
                apply_invalid(
                    "`index` must be the 0-based position in the `lsp_request codeAction` list"
                        .to_string(),
                )
            })?;
            Ok(ApplyRequest::CodeAction {
                start,
                end,
                index: usize::try_from(index).unwrap_or(usize::MAX),
            })
        }
        "rename" => {
            let new_name = args
                .get("new_name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .ok_or_else(|| {
                    apply_invalid("`new_name` must be a non-empty string".to_string())
                })?;
            Ok(ApplyRequest::Rename {
                position: position("line", "column")?,
                new_name: new_name.to_string(),
            })
        }
        "format" => {
            let tab_size = match args.get("tab_size") {
                None => None,
                Some(value) => {
                    let size = value.as_u64().filter(|n| *n >= 1).ok_or_else(|| {
                        apply_invalid("`tab_size` must be an integer >= 1".to_string())
                    })?;
                    Some(
                        u32::try_from(size)
                            .map_err(|_| apply_invalid("`tab_size` is too large".to_string()))?,
                    )
                }
            };
            let insert_spaces = match args.get("insert_spaces") {
                None => None,
                Some(value) => Some(value.as_bool().ok_or_else(|| {
                    apply_invalid("`insert_spaces` must be a boolean".to_string())
                })?),
            };
            Ok(ApplyRequest::Format {
                tab_size,
                insert_spaces,
            })
        }
        other => Err(apply_invalid(format!(
            "unknown action `{other}` (expected one of codeAction, rename, format)"
        ))),
    }
}

/// Converts a `WorkspaceEdit` into per-file text edits for files inside `workspace_root`.
///
/// # Errors
/// Refuses file operations, targets outside the workspace, malformed edits, and plans above
/// [`MAX_APPLY_FILES`].
fn workspace_edit_to_plan(edit: &Value, workspace_root: &Path) -> Result<ApplyPlan, ToolsError> {
    let mut files: BTreeMap<PathBuf, Vec<LspTextEdit>> = BTreeMap::new();
    if let Some(changes) = edit.get("changes").and_then(Value::as_object) {
        for (uri, list) in changes {
            let Some(list) = list.as_array() else {
                return Err(apply_invalid(format!(
                    "malformed `changes` entry for `{uri}`: expected an edit list"
                )));
            };
            let edits = list
                .iter()
                .map(parse_text_edit)
                .collect::<Result<Vec<_>, _>>()?;
            if !edits.is_empty() {
                files
                    .entry(edit_target_path(uri, workspace_root)?)
                    .or_default()
                    .extend(edits);
            }
        }
    }
    for change in edit
        .get("documentChanges")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(kind) = change.get("kind").and_then(Value::as_str) {
            let target = change
                .get("uri")
                .or_else(|| change.get("oldUri"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            return Err(apply_invalid(format!(
                "the server asked to `{kind}` `{target}`; `lsp_apply` only applies text edits — create, move, or delete files explicitly"
            )));
        }
        let uri = change
            .pointer("/textDocument/uri")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let edits = change
            .get("edits")
            .and_then(Value::as_array)
            .ok_or_else(|| apply_invalid(format!("malformed `documentChanges` entry for `{uri}`")))?
            .iter()
            .map(parse_text_edit)
            .collect::<Result<Vec<_>, _>>()?;
        if !edits.is_empty() {
            files
                .entry(edit_target_path(uri, workspace_root)?)
                .or_default()
                .extend(edits);
        }
    }
    if files.is_empty() {
        return Ok(ApplyPlan::NoChanges(
            "the server returned an empty edit".to_string(),
        ));
    }
    if files.len() > MAX_APPLY_FILES {
        return Err(apply_invalid(format!(
            "the edit touches {} files; `lsp_apply` is capped at {MAX_APPLY_FILES} — narrow the change",
            files.len()
        )));
    }
    Ok(ApplyPlan::Files(
        files
            .into_iter()
            .map(|(path, edits)| FileEdits { path, edits })
            .collect(),
    ))
}

/// Resolves an edit-target URI to its path relative to `workspace_root`.
///
/// # Errors
/// Refuses non-`file://` URIs and targets outside the workspace.
fn edit_target_path(uri: &str, workspace_root: &Path) -> Result<PathBuf, ToolsError> {
    let Some(path) = file_uri_to_path_text(uri) else {
        return Err(apply_invalid(format!(
            "unsupported edit target `{uri}` (only `file://` URIs are applied)"
        )));
    };
    let relative = Path::new(&path)
        .strip_prefix(Path::new(&normalized_path_text(workspace_root)))
        .map_err(|_| apply_invalid(format!("edit target `{path}` is outside the workspace")))?
        .to_path_buf();
    if relative.as_os_str().is_empty() {
        return Err(apply_invalid(format!(
            "edit target `{path}` is the workspace root, not a file"
        )));
    }
    Ok(relative)
}

/// `file` relative to `workspace_root` (compared as normalized text, so a canonicalized root
/// matches); `file` itself when it is not inside the root.
fn workspace_relative(file: &Path, workspace_root: &Path) -> PathBuf {
    Path::new(&normalized_path_text(file))
        .strip_prefix(Path::new(&normalized_path_text(workspace_root)))
        .map(Path::to_path_buf)
        .unwrap_or_else(|_| file.to_path_buf())
}

/// Parses one LSP `TextEdit`.
///
/// # Errors
/// Returns [`ToolsError::InvalidInput`] when the `range` or its positions are missing.
fn parse_text_edit(edit: &Value) -> Result<LspTextEdit, ToolsError> {
    let malformed = || apply_invalid(format!("malformed edit (missing `range`): {edit}"));
    let position = |pointer: &str| -> Result<LspPosition, ToolsError> {
        match (
            edit.pointer(&format!("{pointer}/line")),
            edit.pointer(&format!("{pointer}/character")),
        ) {
            (Some(line), Some(character)) => match (line.as_u64(), character.as_u64()) {
                (Some(line), Some(character)) => Ok(LspPosition { line, character }),
                _ => Err(malformed()),
            },
            _ => Err(malformed()),
        }
    };
    let start = position("/range/start")?;
    let end = position("/range/end")?;
    Ok(LspTextEdit {
        start,
        end,
        new_text: edit
            .get("newText")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    })
}

fn describe_json_shape(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// Byte offset of `position` in `text` (0-based line, UTF-16 `character`); the position may sit
/// at the end of a line or right after a final newline.
///
/// # Errors
/// Returns [`ToolsError::InvalidInput`] when the position is past the end of the line or text.
pub(crate) fn lsp_position_to_offset(text: &str, pos: LspPosition) -> Result<usize, ToolsError> {
    let beyond = || {
        apply_invalid(format!(
            "position {}:{} is past the end of the document",
            pos.line + 1,
            pos.character + 1
        ))
    };
    let mut line_start = 0usize;
    let mut line_count = 0u64;
    for segment in text.split_inclusive('\n') {
        if line_count != pos.line {
            line_start += segment.len();
            line_count += 1;
            continue;
        }
        let body = segment
            .strip_suffix("\r\n")
            .or_else(|| segment.strip_suffix('\n'))
            .unwrap_or(segment);
        let mut units = 0u64;
        let mut offset = 0usize;
        for ch in body.chars() {
            if units >= pos.character {
                return Ok(line_start + offset);
            }
            units += ch.len_utf16() as u64;
            offset += ch.len_utf8();
        }
        return if units == pos.character {
            Ok(line_start + offset)
        } else {
            Err(beyond())
        };
    }
    // Past the last line only the position right after a final newline exists.
    if pos.line == line_count && pos.character == 0 {
        return Ok(text.len());
    }
    Err(beyond())
}

/// Applies `edits` to `text` (overlaps refused), returning the new text.
///
/// # Errors
/// Returns [`ToolsError::InvalidInput`] for inverted, overlapping, or out-of-range edits.
pub(crate) fn apply_lsp_edits(text: &str, edits: &[LspTextEdit]) -> Result<String, ToolsError> {
    let mut ranges = edits
        .iter()
        .map(|edit| {
            let start = lsp_position_to_offset(text, edit.start)?;
            let end = lsp_position_to_offset(text, edit.end)?;
            if end < start {
                return Err(apply_invalid(format!(
                    "edit range {}:{}–{}:{} ends before it starts",
                    edit.start.line + 1,
                    edit.start.character + 1,
                    edit.end.line + 1,
                    edit.end.character + 1
                )));
            }
            Ok((start, end, edit.new_text.as_str()))
        })
        .collect::<Result<Vec<_>, ToolsError>>()?;
    ranges.sort_by_key(|(start, end, _)| (*start, *end));
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for (start, end, new_text) in ranges {
        if start < cursor {
            return Err(apply_invalid(
                "the server returned overlapping edits; nothing was written".to_string(),
            ));
        }
        out.push_str(&text[cursor..start]);
        out.push_str(new_text);
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    Ok(out)
}

/// Infers `(tabSize, insertSpaces)` from the document's indentation: any leading tab means
/// tabs; otherwise the smallest non-zero indent of a non-blank line is the tab size (4 when no
/// line is indented).
pub(crate) fn detect_format_options(text: &str) -> (u32, bool) {
    let mut min_indent = u32::MAX;
    for line in text.lines() {
        let indent: String = line
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        if indent.contains('\t') {
            return (4, false);
        }
        if !indent.is_empty() && line.len() > indent.len() {
            min_indent = min_indent.min(indent.chars().count() as u32);
        }
    }
    (
        if min_indent == u32::MAX {
            4
        } else {
            min_indent
        },
        true,
    )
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

/// Follow-up round trips an `lsp_request` action needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FeatureSteps {
    /// One request; its result renders as is.
    Single,
    /// `workspace/symbol`: a `query` parameter, no position, no `textDocument`.
    Query,
    /// `textDocument/prepareCallHierarchy`, then `incomingCalls`/`outgoingCalls` on the item.
    CallHierarchy,
    /// `textDocument/completion`, then `completionItem/resolve` on the `index`-th item.
    ResolveCompletion,
}

/// One `lsp_request` action.
struct FeatureAction {
    method: &'static str,
    /// Needs `line`/`column`.
    positional: bool,
    /// Takes `end_line`/`end_column`.
    ranged: bool,
    steps: FeatureSteps,
}

/// `lsp_request` actions by tool argument name.
const FEATURE_ACTIONS: &[(&str, FeatureAction)] = &[
    (
        "hover",
        FeatureAction {
            method: "textDocument/hover",
            positional: true,
            ranged: false,
            steps: FeatureSteps::Single,
        },
    ),
    (
        "definition",
        FeatureAction {
            method: "textDocument/definition",
            positional: true,
            ranged: false,
            steps: FeatureSteps::Single,
        },
    ),
    (
        "declaration",
        FeatureAction {
            method: "textDocument/declaration",
            positional: true,
            ranged: false,
            steps: FeatureSteps::Single,
        },
    ),
    (
        "typeDefinition",
        FeatureAction {
            method: "textDocument/typeDefinition",
            positional: true,
            ranged: false,
            steps: FeatureSteps::Single,
        },
    ),
    (
        "implementation",
        FeatureAction {
            method: "textDocument/implementation",
            positional: true,
            ranged: false,
            steps: FeatureSteps::Single,
        },
    ),
    (
        "references",
        FeatureAction {
            method: "textDocument/references",
            positional: true,
            ranged: false,
            steps: FeatureSteps::Single,
        },
    ),
    (
        "documentSymbol",
        FeatureAction {
            method: "textDocument/documentSymbol",
            positional: false,
            ranged: false,
            steps: FeatureSteps::Single,
        },
    ),
    (
        "completion",
        FeatureAction {
            method: "textDocument/completion",
            positional: true,
            ranged: false,
            steps: FeatureSteps::Single,
        },
    ),
    (
        "codeAction",
        FeatureAction {
            method: "textDocument/codeAction",
            positional: true,
            ranged: true,
            steps: FeatureSteps::Single,
        },
    ),
    (
        "workspaceSymbol",
        FeatureAction {
            method: "workspace/symbol",
            positional: false,
            ranged: false,
            steps: FeatureSteps::Query,
        },
    ),
    (
        "callHierarchy",
        FeatureAction {
            method: "textDocument/prepareCallHierarchy",
            positional: true,
            ranged: false,
            steps: FeatureSteps::CallHierarchy,
        },
    ),
    (
        "resolveCompletion",
        FeatureAction {
            method: "textDocument/completion",
            positional: true,
            ranged: false,
            steps: FeatureSteps::ResolveCompletion,
        },
    ),
];

/// Most items an action lists before a `… N more` trailer.
const FEATURE_LIST_CAP: usize = 50;

/// Most documentation lines a resolved completion shows before a `… N more lines` trailer.
const FEATURE_DOC_CAP: usize = 40;

/// A validated `lsp_request`: the first request plus the follow-up it needs.
#[derive(Debug, Clone)]
pub(crate) struct FeatureRequest {
    /// LSP method of the first request.
    pub method: &'static str,
    /// Params of the first request (0-based positions).
    pub params: Value,
    /// Follow-up round trips.
    pub steps: FeatureSteps,
    /// `callHierarchy`: `"incoming"` or `"outgoing"`.
    pub direction: Option<&'static str>,
    /// `resolveCompletion`: index into the completion list.
    pub index: Option<usize>,
    /// Whether the first request is workspace-level (no `textDocument`).
    pub workspace_level: bool,
}

/// Builds the first LSP request of an `lsp_request` action from the tool arguments. Tool
/// positions are 1-based (`line`, `column`, UTF-16 code units); the params are 0-based.
///
/// # Errors
/// Returns [`ToolsError::invalid`] for unknown actions, missing positions, non-positive
/// numbers, a missing `query`, an invalid `direction`, and a missing `index`.
pub(crate) fn build_feature_request(
    action: &str,
    args: &Value,
) -> Result<FeatureRequest, ToolsError> {
    let invalid = |message: String| ToolsError::invalid(format!("`lsp_request`: {message}"));
    let Some(feature) = FEATURE_ACTIONS
        .iter()
        .find(|(name, ..)| *name == action)
        .map(|(_, feature)| feature)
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
    if feature.positional {
        let number = |key: &str| -> Result<u64, ToolsError> {
            args.get(key)
                .and_then(Value::as_u64)
                .filter(|n| *n >= 1)
                .ok_or_else(|| invalid(format!("`{key}` must be an integer >= 1")))
        };
        let line = number("line")?;
        let column = number("column")?;
        let start = json!({ "line": line - 1, "character": column - 1 });
        if feature.ranged {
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
    let (mut direction, mut index) = (None, None);
    match feature.steps {
        FeatureSteps::Single => {}
        FeatureSteps::Query => {
            params["query"] = json!(
                args.get("query")
                    .and_then(Value::as_str)
                    .filter(|query| !query.is_empty())
                    .ok_or_else(|| invalid("`query` must be a non-empty string".to_string()))?
            );
        }
        FeatureSteps::CallHierarchy => {
            direction = Some(match args.get("direction").and_then(Value::as_str) {
                Some("incoming") => "incoming",
                Some("outgoing") => "outgoing",
                _ => {
                    return Err(invalid(
                        "`direction` must be `incoming` or `outgoing`".to_string(),
                    ));
                }
            });
        }
        FeatureSteps::ResolveCompletion => {
            index = Some(
                usize::try_from(args.get("index").and_then(Value::as_u64).ok_or_else(|| {
                    invalid(
                        "`index` must be the 0-based position in the `lsp_request completion` list"
                            .to_string(),
                    )
                })?)
                .unwrap_or(usize::MAX),
            );
        }
    }
    Ok(FeatureRequest {
        method: feature.method,
        params,
        steps: feature.steps,
        direction,
        index,
        workspace_level: feature.steps == FeatureSteps::Query,
    })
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
                .map(completion_line)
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
        "workspaceSymbol" | "callHierarchy" => {
            let items = result.as_array().map_or(&[][..], Vec::as_slice);
            let mut lines: Vec<String> = items
                .iter()
                .take(FEATURE_LIST_CAP)
                .filter_map(|item| {
                    let name = item.get("name").and_then(Value::as_str)?;
                    let location = item
                        .get("location")
                        .filter(|location| location.is_object())
                        .or_else(|| item.get("uri").map(|_| item));
                    let mut line = name.to_string();
                    if let Some(kind) = item.get("kind").and_then(Value::as_u64) {
                        line.push_str(&format!(" — {}", symbol_kind_name(kind)));
                    }
                    if let Some(container) = item
                        .get("containerName")
                        .or_else(|| item.get("detail"))
                        .and_then(Value::as_str)
                        .filter(|container| !container.is_empty())
                    {
                        line.push_str(&format!(" — {container}"));
                    }
                    if let Some(location) = location {
                        line.push_str(&format!(" — {}", format_location(location, workspace_root)));
                    }
                    Some(line)
                })
                .collect();
            if let Some(extra) = items
                .len()
                .checked_sub(FEATURE_LIST_CAP)
                .filter(|extra| *extra > 0)
            {
                lines.push(format!("… {extra} more"));
            }
            if lines.is_empty() {
                match action {
                    "workspaceSymbol" => format!(
                        "No workspace symbols matching `{}`.",
                        args.get("query")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                    ),
                    _ => format!(
                        "No {} calls at {anchor}.",
                        args.get("direction")
                            .and_then(Value::as_str)
                            .unwrap_or("incoming")
                    ),
                }
            } else {
                lines.join("\n")
            }
        }
        "resolveCompletion" => {
            let mut out = completion_line(result);
            if let Some(docs) = documentation_text(result.get("documentation")) {
                out.push_str("\n\n");
                out.push_str(&docs);
            }
            out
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
    let Some(path) = file_uri_to_path_text(uri) else {
        return uri.to_string();
    };
    match Path::new(&path).strip_prefix(Path::new(&normalized_path_text(workspace_root))) {
        Ok(relative) => relative.display().to_string(),
        Err(_) => path,
    }
}

/// `file://` URI → native path text (drive-letter slash dropped, percent-decoded, `/` turned
/// into native separators, `\\?\` verbatim prefix removed); `None` for any other URI.
fn file_uri_to_path_text(uri: &str) -> Option<String> {
    let raw = uri.strip_prefix("file://")?;
    let decoded = percent_decode(raw);
    let decoded = decoded
        .strip_prefix('/')
        .filter(|rest| is_drive_letter(rest))
        .map_or(decoded.as_str(), |_| &decoded[1..]);
    Some(native_separators(strip_verbatim(decoded)).into_owned())
}

/// A path as comparable text: native separators, no `\\?\` verbatim prefix.
fn normalized_path_text(path: &Path) -> String {
    native_separators(strip_verbatim(&path.to_string_lossy())).into_owned()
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

/// One completion item as `label — kind — detail`.
fn completion_line(item: &Value) -> String {
    let mut line = item
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if let Some(kind) = item.get("kind").and_then(Value::as_u64) {
        line.push_str(&format!(" — {}", completion_kind_name(kind)));
    }
    if let Some(detail) = item
        .get("detail")
        .and_then(Value::as_str)
        .filter(|detail| !detail.is_empty())
    {
        line.push_str(&format!(" — {detail}"));
    }
    line
}

/// `documentation` as text (plain string or `{ kind, value }`), capped at [`FEATURE_DOC_CAP`]
/// lines.
fn documentation_text(value: Option<&Value>) -> Option<String> {
    let text = value
        .and_then(|docs| {
            docs.as_str()
                .or_else(|| docs.get("value").and_then(Value::as_str))
        })
        .filter(|text| !text.is_empty())?;
    let mut out = text
        .lines()
        .take(FEATURE_DOC_CAP)
        .collect::<Vec<_>>()
        .join("\n");
    let extra = text.lines().count().saturating_sub(FEATURE_DOC_CAP);
    if extra > 0 {
        out.push_str(&format!("\n… {extra} more lines"));
    }
    Some(out)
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

    fn pos(line: u64, character: u64) -> LspPosition {
        LspPosition { line, character }
    }

    fn edit(start: LspPosition, end: LspPosition, new_text: &str) -> LspTextEdit {
        LspTextEdit {
            start,
            end,
            new_text: new_text.to_string(),
        }
    }

    #[test]
    fn lsp_position_to_offset_counts_utf16_units_and_allows_end_positions() {
        // `é` is 2 UTF-8 bytes / 1 UTF-16 unit; `😀` is 4 bytes / 2 units.
        let text = "é😀x\r\nab\n";
        let offset =
            |line: u64, character: u64| lsp_position_to_offset(text, pos(line, character)).unwrap();
        assert_eq!(offset(0, 0), 0);
        assert_eq!(offset(0, 1), 2);
        assert_eq!(offset(0, 3), 6);
        // End of line, before the CRLF terminator.
        assert_eq!(offset(0, 4), 7);
        assert_eq!(offset(1, 0), 9);
        assert_eq!(offset(1, 2), 11);
        // Right after the final newline.
        assert_eq!(offset(2, 0), 12);
        assert!(lsp_position_to_offset(text, pos(0, 5)).is_err());
        assert!(lsp_position_to_offset(text, pos(1, 3)).is_err());
        assert!(lsp_position_to_offset(text, pos(2, 1)).is_err());
        assert!(lsp_position_to_offset(text, pos(3, 0)).is_err());
        assert_eq!(lsp_position_to_offset("", pos(0, 0)).unwrap(), 0);
        assert!(lsp_position_to_offset("", pos(0, 1)).is_err());
    }

    #[test]
    fn apply_lsp_edits_splices_sorted_non_overlapping_ranges() {
        let text = "fn a() {\n    sample();\n}\n";
        // Deliberately out of order.
        let edits = [
            edit(pos(2, 0), pos(2, 1), "} // done"),
            edit(pos(0, 0), pos(0, 0), "use crate::sample;\n"),
            edit(pos(1, 4), pos(1, 10), "sample2"),
        ];
        assert_eq!(
            apply_lsp_edits(text, &edits).unwrap(),
            "use crate::sample;\nfn a() {\n    sample2();\n} // done\n"
        );
        assert_eq!(
            apply_lsp_edits("abc", &[edit(pos(0, 3), pos(0, 3), "!")]).unwrap(),
            "abc!"
        );
        assert_eq!(apply_lsp_edits("abc", &[]).unwrap(), "abc");
    }

    #[test]
    fn apply_lsp_edits_refuses_inverted_overlapping_and_stale_ranges() {
        let text = "abcdef\n";
        let err = |edits: &[LspTextEdit]| apply_lsp_edits(text, edits).unwrap_err().to_string();
        assert!(err(&[edit(pos(0, 3), pos(0, 1), "x")]).contains("ends before it starts"));
        assert!(
            err(&[
                edit(pos(0, 1), pos(0, 4), "x"),
                edit(pos(0, 3), pos(0, 5), "y"),
            ])
            .contains("overlapping")
        );
        assert!(err(&[edit(pos(0, 2), pos(0, 9), "x")]).contains("past the end"));
        assert!(err(&[edit(pos(7, 0), pos(7, 0), "x")]).contains("past the end"));
        // Zero-width insertions at one offset never overlap.
        assert_eq!(
            apply_lsp_edits(
                text,
                &[
                    edit(pos(0, 2), pos(0, 2), "X"),
                    edit(pos(0, 2), pos(0, 2), "Y"),
                ]
            )
            .unwrap(),
            "abXYcdef\n"
        );
    }

    #[test]
    fn detect_format_options_follows_the_leading_whitespace() {
        assert_eq!(detect_format_options("fn a() {\n    x();\n}\n"), (4, true));
        assert_eq!(detect_format_options("a\n      b\n  c\n"), (2, true));
        assert_eq!(detect_format_options("fn a() {\n\t x();\n}\n"), (4, false));
        assert_eq!(detect_format_options("fn a() {}\n\n"), (4, true));
        assert_eq!(detect_format_options(""), (4, true));
    }

    #[test]
    fn build_apply_request_validates_arguments() {
        assert_eq!(
            build_apply_request("format", &json!({ "path": "a.rs" })).unwrap(),
            ApplyRequest::Format {
                tab_size: None,
                insert_spaces: None,
            }
        );
        assert_eq!(
            build_apply_request(
                "rename",
                &json!({ "line": 2, "column": 5, "new_name": "b" })
            )
            .unwrap(),
            ApplyRequest::Rename {
                position: pos(1, 4),
                new_name: "b".to_string(),
            }
        );
        assert_eq!(
            build_apply_request("codeAction", &json!({ "line": 2, "column": 5, "index": 0 }))
                .unwrap(),
            ApplyRequest::CodeAction {
                start: pos(1, 4),
                end: pos(1, 4),
                index: 0,
            }
        );
        assert_eq!(
            build_apply_request(
                "codeAction",
                &json!({ "line": 2, "column": 5, "end_line": 3, "end_column": 1, "index": 1 })
            )
            .unwrap(),
            ApplyRequest::CodeAction {
                start: pos(1, 4),
                end: pos(2, 0),
                index: 1,
            }
        );
        assert_eq!(
            build_apply_request("format", &json!({ "tab_size": 2, "insert_spaces": true }))
                .unwrap(),
            ApplyRequest::Format {
                tab_size: Some(2),
                insert_spaces: Some(true),
            }
        );
        let err =
            |action: &str, args: &Value| build_apply_request(action, args).unwrap_err().to_string();
        assert!(err("codeAction", &json!({ "line": 2, "column": 5 })).contains("`index` must be"));
        assert!(
            err(
                "codeAction",
                &json!({ "line": 2, "column": 5, "end_line": 3 })
            )
            .contains("go together")
        );
        assert!(
            err(
                "rename",
                &json!({ "line": 2, "column": 0, "new_name": "b" })
            )
            .contains(">= 1")
        );
        assert!(
            err("rename", &json!({ "line": 2, "column": 5, "new_name": "" })).contains("non-empty")
        );
        assert!(err("format", &json!({ "tab_size": 0 })).contains(">= 1"));
        assert!(err("format", &json!({ "insert_spaces": "yes" })).contains("boolean"));
        assert!(err("hover", &json!({})).contains("unknown action `hover`"));
    }

    #[test]
    fn workspace_edit_plan_merges_changes_and_refuses_file_operations() {
        let root = Path::new("/tekvra-root/repo");
        let text_edit = |line: u64, new_text: &str| {
            json!({
                "range": {
                    "start": { "line": line, "character": 1 },
                    "end": { "line": line, "character": 4 },
                },
                "newText": new_text,
            })
        };
        let edit = json!({
            "changes": { "file:///tekvra-root/repo/src/a.rs": [text_edit(0, "x")] },
            "documentChanges": [
                { "textDocument": { "uri": "file:///tekvra-root/repo/src/a.rs", "version": 2 },
                  "edits": [text_edit(3, "y")] },
                { "textDocument": { "uri": "file:///tekvra-root/repo/b.rs", "version": 2 },
                  "edits": [] },
            ],
        });
        let ApplyPlan::Files(files) = workspace_edit_to_plan(&edit, root).unwrap() else {
            panic!("expected a file plan");
        };
        assert_eq!(files.len(), 1, "empty edit lists are dropped");
        assert_eq!(files[0].path, Path::new("src").join("a.rs"));
        assert_eq!(files[0].edits.len(), 2);

        let err = |edit: &Value| workspace_edit_to_plan(edit, root).unwrap_err().to_string();
        assert!(
            err(&json!({
                "documentChanges": [{ "kind": "create", "uri": "file:///tekvra-root/repo/new.rs" }]
            }))
            .contains("`create` `file:///tekvra-root/repo/new.rs`")
        );
        assert!(
            err(&json!({
                "documentChanges": [{ "kind": "rename", "oldUri": "file:///tekvra-root/repo/a.rs",
                                      "newUri": "file:///tekvra-root/repo/b.rs" }]
            }))
            .contains("`rename` `file:///tekvra-root/repo/a.rs`")
        );
        assert!(
            err(&json!({
                "changes": { "file:///usr/lib/rust/stdlib.rs": [text_edit(0, "x")] }
            }))
            .contains("outside the workspace")
        );
        assert!(
            err(&json!({
                "changes": { "untitled:Untitled-1": [text_edit(0, "x")] }
            }))
            .contains("unsupported edit target")
        );
        assert!(
            err(&json!({
                "changes": { "file:///tekvra-root/repo/src/a.rs": [json!({ "newText": "x" })] }
            }))
            .contains("malformed edit")
        );
        assert_eq!(
            workspace_edit_to_plan(&json!({ "changes": {} }), root).unwrap(),
            ApplyPlan::NoChanges("the server returned an empty edit".to_string())
        );
        let many: serde_json::Map<String, Value> = (0..MAX_APPLY_FILES + 1)
            .map(|i| {
                (
                    format!("file:///tekvra-root/repo/f{i}.rs"),
                    json!([text_edit(0, "x")]),
                )
            })
            .collect();
        assert!(err(&json!({ "changes": many })).contains("capped at 32"));
    }

    #[test]
    fn build_feature_request_validates_workspace_symbol_call_hierarchy_and_resolve() {
        let request = build_feature_request(
            "workspaceSymbol",
            &json!({ "path": "a.rs", "query": "sample" }),
        )
        .unwrap();
        assert_eq!(request.method, "workspace/symbol");
        assert!(request.workspace_level);
        assert_eq!(request.params, json!({ "query": "sample" }));
        assert_eq!(request.steps, FeatureSteps::Query);

        let request = build_feature_request(
            "callHierarchy",
            &json!({ "line": 2, "column": 5, "direction": "outgoing" }),
        )
        .unwrap();
        assert_eq!(request.method, "textDocument/prepareCallHierarchy");
        assert_eq!(request.direction, Some("outgoing"));
        assert_eq!(
            request.params,
            json!({ "position": { "line": 1, "character": 4 } })
        );
        assert!(!request.workspace_level);

        let request = build_feature_request(
            "resolveCompletion",
            &json!({ "line": 2, "column": 5, "index": 3 }),
        )
        .unwrap();
        assert_eq!(request.method, "textDocument/completion");
        assert_eq!(request.index, Some(3));
        assert_eq!(request.steps, FeatureSteps::ResolveCompletion);

        let err = |action: &str, args: &Value| {
            build_feature_request(action, args).unwrap_err().to_string()
        };
        assert!(
            err("workspaceSymbol", &json!({ "query": "" }))
                .contains("`query` must be a non-empty string")
        );
        assert!(
            err("callHierarchy", &json!({ "line": 2, "column": 5 }))
                .contains("`direction` must be")
        );
        assert!(
            err(
                "callHierarchy",
                &json!({ "line": 2, "column": 5, "direction": "up" })
            )
            .contains("`direction` must be")
        );
        assert!(
            err("resolveCompletion", &json!({ "line": 2, "column": 5 }))
                .contains("`index` must be")
        );
        // `workspaceSymbol` takes no position: a stray `line` is simply ignored.
        assert!(
            build_feature_request("workspaceSymbol", &json!({ "query": "x", "line": 0 })).is_ok()
        );
    }

    #[test]
    fn format_feature_result_renders_symbols_calls_and_resolved_completions() {
        let root = Path::new("/tekvra-root/repo");
        let location = |uri: &str, line: u64, col: u64| {
            json!({
                "uri": uri,
                "range": {
                    "start": { "line": line, "character": col },
                    "end": { "line": line, "character": col + 6 },
                },
            })
        };
        let symbols = json!([
            { "name": "sample", "kind": 12, "location": location("file:///tekvra-root/repo/src/a.rs", 1, 4),
              "containerName": "crate::a" },
            { "name": "Sample", "kind": 23, "location": location("file:///usr/lib/rust/stdlib.rs", 41, 2) },
            { "name": "no-location" },
        ]);
        assert_eq!(
            format_feature_result(
                "workspaceSymbol",
                &symbols,
                root,
                "a.rs",
                &json!({ "query": "sample" })
            ),
            format!(
                "sample — Function — crate::a — {}\nSample — Struct — {}\nno-location",
                native("src/a.rs:2:5"),
                native("/usr/lib/rust/stdlib.rs:42:3")
            )
        );
        assert_eq!(
            format_feature_result(
                "workspaceSymbol",
                &json!([]),
                root,
                "a.rs",
                &json!({ "query": "zzz" })
            ),
            "No workspace symbols matching `zzz`."
        );
        let calls = json!([{
            "name": "host", "kind": 12, "uri": "file:///tekvra-root/repo/src/other.rs",
            "range": { "start": { "line": 9, "character": 3 }, "end": { "line": 9, "character": 7 } },
            "detail": "fn host()",
        }]);
        assert_eq!(
            format_feature_result(
                "callHierarchy",
                &calls,
                root,
                "a.rs",
                &json!({ "line": 2, "column": 5, "direction": "incoming" })
            ),
            format!(
                "host — Function — fn host() — {}",
                native("src/other.rs:10:4")
            )
        );
        assert_eq!(
            format_feature_result(
                "callHierarchy",
                &json!([]),
                root,
                "a.rs",
                &json!({ "line": 2, "column": 5, "direction": "outgoing" })
            ),
            "No outgoing calls at a.rs:2:5."
        );
        // Lists cap at 50 with a trailer.
        let many: Vec<Value> = (0..60)
            .map(|i| json!({ "name": format!("s{i}"), "kind": 12, "location": location("file:///tekvra-root/repo/a.rs", 0, 0) }))
            .collect();
        let out = format_feature_result(
            "workspaceSymbol",
            &Value::Array(many),
            root,
            "a.rs",
            &json!({ "query": "s" }),
        );
        assert!(out.ends_with("… 10 more"), "{out}");
        assert_eq!(out.lines().count(), 51);

        let resolved = json!({
            "label": "item2", "kind": 3, "detail": "resolved",
            "documentation": { "kind": "markdown", "value": "Line one\nLine two" },
        });
        assert_eq!(
            format_feature_result(
                "resolveCompletion",
                &resolved,
                root,
                "a.rs",
                &json!({ "index": 2 })
            ),
            "item2 — Function — resolved\n\nLine one\nLine two"
        );
        let long: String = (0..45).map(|i| format!("l{i}\n")).collect();
        let out = format_feature_result(
            "resolveCompletion",
            &json!({ "label": "x", "documentation": long }),
            root,
            "a.rs",
            &json!({}),
        );
        assert!(out.ends_with("… 5 more lines"), "{out}");
        assert_eq!(out.lines().count(), 43);
    }
}
