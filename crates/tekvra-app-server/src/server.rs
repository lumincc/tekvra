//! Stateful Codex v2 JSON-RPC 2.0 dispatcher, policy mapper, event-to-notification bridge,
//! and bidirectional server-to-client approval/question correlation.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use jiff::Timestamp;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tekvra_config::{CURRENT_CONFIG_VERSION, ResolvedConfig, TekvraToml};
use tekvra_core::{
    CompactionConfig, PluginToolExecutor, ReviewTarget, SessionBootstrap, SessionHandle,
    run_code_review, spawn_session,
};
use tekvra_protocol::codex_v2::{
    CodexApprovalPolicy, CodexApprovalsReviewer, CodexFileUpdateChange, CodexItemExecutionStatus,
    CodexReviewTarget, CodexSandboxMode, CodexSandboxPolicy, CodexThread, CodexThreadItem,
    CodexThreadStatus, CodexTurn, CodexTurnStatus, CodexUserInput,
    CommandExecutionRequestApprovalParams, FileChangeRequestApprovalParams, InitializeParams,
    InitializeResponse, JsonRpcErrorBody, JsonRpcErrorResponse, JsonRpcId, JsonRpcNotification,
    JsonRpcRequest, JsonRpcResponse, ToolRequestUserInputParams, ToolUserInputQuestion,
    map_codex_policy,
};
use tekvra_protocol::{
    ApprovalResolution, GrantLifetime, InputDeliveryMode, PermissionMode, RevertScope,
    SessionCommand, SessionEvent, ToolOutput,
};
use tekvra_providers::{
    CredentialStore, LoopbackOAuthListener, ModelRouter, OAuthProviderEndpoints, ProviderDriver,
    ProviderRegistry, SecretToken, StoredOAuthAccount, ToolDefinition, build_oauth_http_client,
    exchange_oauth_token, generate_pkce_pair,
};
use tekvra_storage::{
    RolloutLog, SessionSummary, StateIndex, StorageError, WorkspaceSnapshotStore,
    snapshots::resolve_turn_id,
};
use tekvra_tools::{McpAuthStatus, McpGateway, PtyCommandRequest, PtySessionManager};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::fuzzy::fuzzy_file_search;

/// Construction bundle for [`AppServerState`].
pub struct AppServerStateInit {
    /// Resolved Tekvra configuration.
    pub config: ResolvedConfig,
    /// Provider catalog.
    pub provider_registry: ProviderRegistry,
    /// Model router.
    pub router: ModelRouter,
    /// Async LLM provider driver.
    pub driver: Arc<dyn ProviderDriver>,
    /// Shared SQLite state index.
    pub state_index: Arc<Mutex<StateIndex>>,
    /// Workspace file snapshot store.
    pub snapshots: WorkspaceSnapshotStore,
    /// Optional MCP gateway.
    pub mcp_gateway: Option<Arc<dyn McpGateway>>,
    /// Optional opt-in Luau plugin executor.
    pub plugin_executor: Option<Arc<dyn PluginToolExecutor>>,
    /// Optional extra plugin tool definitions.
    pub extra_plugin_tools: Vec<ToolDefinition>,
}

struct LoadedThread {
    handle: SessionHandle,
    thread: CodexThread,
    approval_policy: CodexApprovalPolicy,
    approvals_reviewer: CodexApprovalsReviewer,
    model: String,
}

/// Shared multi-thread server state across stdio, Unix socket, or WebSocket connections.
#[derive(Clone)]
pub struct AppServerState {
    config: Arc<Mutex<ResolvedConfig>>,
    provider_registry: ProviderRegistry,
    router: ModelRouter,
    driver: Arc<dyn ProviderDriver>,
    state_index: Arc<Mutex<StateIndex>>,
    snapshots: WorkspaceSnapshotStore,
    pty_manager: PtySessionManager,
    mcp_gateway: Option<Arc<dyn McpGateway>>,
    plugin_executor: Option<Arc<dyn PluginToolExecutor>>,
    extra_plugin_tools: Vec<ToolDefinition>,
    loaded: Arc<Mutex<BTreeMap<String, LoadedThread>>>,
    login_endpoints: Option<OAuthProviderEndpoints>,
}

impl AppServerState {
    /// Builds a new [`AppServerState`].
    #[must_use]
    pub fn new(init: AppServerStateInit) -> Self {
        Self {
            config: Arc::new(Mutex::new(init.config)),
            provider_registry: init.provider_registry,
            router: init.router,
            driver: init.driver,
            state_index: init.state_index,
            snapshots: init.snapshots,
            pty_manager: PtySessionManager::new(None),
            mcp_gateway: init.mcp_gateway,
            plugin_executor: init.plugin_executor,
            extra_plugin_tools: init.extra_plugin_tools,
            loaded: Arc::new(Mutex::new(BTreeMap::new())),
            login_endpoints: None,
        }
    }

    /// Borrows the workspace file snapshot store.
    #[must_use]
    pub const fn snapshots(&self) -> &WorkspaceSnapshotStore {
        &self.snapshots
    }

    /// Overrides the OAuth endpoints used by `account/login/start` (default: the built-in
    /// `openai` endpoints from [`OAuthProviderEndpoints::for_provider`]).
    ///
    /// Lets embedders and tests point the loopback login at their own authorization server.
    #[must_use]
    pub fn with_login_endpoints(mut self, endpoints: OAuthProviderEndpoints) -> Self {
        self.login_endpoints = Some(endpoints);
        self
    }
}

type PendingClientRpcMap = Arc<Mutex<HashMap<JsonRpcId, oneshot::Sender<Value>>>>;

/// Per-connection JSON-RPC 2.0 state machine enforcing `initialize` handshake ordering
/// and correlating server-originated approval/question/elicitation requests.
pub struct JsonRpcConnection {
    state: AppServerState,
    out_tx: mpsc::UnboundedSender<String>,
    initialized: bool,
    pending_client_rpcs: PendingClientRpcMap,
}

impl JsonRpcConnection {
    /// Creates a new connection bound to `out_tx` (each item is one serialized JSON frame without trailing `\n`).
    #[must_use]
    pub fn new(state: AppServerState, out_tx: mpsc::UnboundedSender<String>) -> Self {
        Self {
            state,
            out_tx,
            initialized: false,
            pending_client_rpcs: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Processes one inbound raw JSON frame (request, notification, or client response to a server request).
    pub async fn handle_raw_frame(&mut self, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let parsed: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                self.send_error(JsonRpcId::Number(0), -32700, format!("Parse error: {e}"));
                return;
            }
        };

        // 1. Client response to a server-initiated request (`id` + `result` or `error`, no `method`)
        if parsed.get("method").is_none()
            && let Some(id_val) = parsed.get("id")
            && let Ok(rpc_id) = serde_json::from_value::<JsonRpcId>(id_val.clone())
        {
            let sender = self
                .pending_client_rpcs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&rpc_id);
            if let Some(tx) = sender {
                let res_payload = parsed.get("result").cloned().unwrap_or(Value::Null);
                let _ = tx.send(res_payload);
            }
            return;
        }

        // 2. Notification (`method` without `id`)
        if parsed.get("id").is_none() {
            if let Ok(notif) = serde_json::from_value::<JsonRpcNotification>(parsed)
                && notif.method == "initialized"
            {
                self.initialized = true;
            }
            return;
        }

        // 3. Client request (`id` + `method`)
        let req: JsonRpcRequest = match serde_json::from_value(parsed) {
            Ok(r) => r,
            Err(e) => {
                self.send_error(
                    JsonRpcId::Number(0),
                    -32600,
                    format!("Invalid Request: {e}"),
                );
                return;
            }
        };

        if req.method == "initialize" {
            match self.handle_initialize(req.params) {
                Ok(val) => {
                    self.initialized = true;
                    self.send_result(req.id, val);
                }
                Err((code, msg)) => self.send_error(req.id, code, msg),
            }
            return;
        }

        if !self.initialized {
            self.send_error(
                req.id,
                -32600,
                "Not initialized: call `initialize` before invoking domain methods".to_string(),
            );
            return;
        }

        let params = req.params.unwrap_or_else(|| json!({}));
        match self.dispatch_method(&req.method, params).await {
            Ok(val) => self.send_result(req.id, val),
            Err((code, msg)) => self.send_error(req.id, code, msg),
        }
    }

    /// Sends a `mcpServer/elicitation/request` server->client RPC and awaits the client's response.
    pub async fn request_mcp_elicitation(
        &self,
        server_name: &str,
        thread_id: &str,
        turn_id: Option<&str>,
    ) -> Value {
        send_server_request(
            &self.out_tx,
            &self.pending_client_rpcs,
            "mcpServer/elicitation/request",
            json!({
                "serverName": server_name,
                "threadId": thread_id,
                "turnId": turn_id,
            }),
        )
        .await
    }

    fn handle_initialize(&self, params: Option<Value>) -> Result<Value, (i64, String)> {
        let p_val = params.ok_or_else(|| (-32602, "missing initialize params".to_string()))?;
        let _init: InitializeParams =
            serde_json::from_value(p_val).map_err(|e| (-32602, e.to_string()))?;
        let cfg = self
            .state
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let resp = InitializeResponse {
            codex_home: cfg.paths.global_config_dir.to_string_lossy().into_owned(),
            platform_family: std::env::consts::FAMILY.to_string(),
            platform_os: std::env::consts::OS.to_string(),
            user_agent: format!("tekvra/{}", env!("CARGO_PKG_VERSION")),
        };
        serde_json::to_value(resp).map_err(|e| (-32603, e.to_string()))
    }

    #[allow(clippy::too_many_lines)]
    async fn dispatch_method(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, (i64, String)> {
        match method {
            "thread/start" => self.rpc_thread_start(params).await,
            "thread/resume" => self.rpc_thread_resume(params).await,
            "thread/fork" => self.rpc_thread_fork(params).await,
            "thread/list" => self.rpc_thread_list(params),
            "thread/loaded/list" => self.rpc_thread_loaded_list(),
            "thread/read" => self.rpc_thread_read(params),
            "thread/archive" => self.rpc_thread_archive(params, true),
            "thread/unarchive" => self.rpc_thread_archive(params, false),
            "thread/rollback" => self.rpc_thread_rollback(params).await,
            "thread/compact/start" => self.rpc_thread_compact_start(params).await,
            "thread/name/set" => self.rpc_thread_set_name(params),
            "turn/start" => self.rpc_turn_start(params).await,
            "turn/steer" => self.rpc_turn_steer(params).await,
            "turn/interrupt" => self.rpc_turn_interrupt(params).await,
            "review/start" => self.rpc_review_start(params).await,
            "command/exec" => self.rpc_command_exec(params).await,
            "command/exec/write" => self.rpc_command_exec_write(params).await,
            "command/exec/resize" => self.rpc_command_exec_resize(params),
            "command/exec/terminate" => self.rpc_command_exec_terminate(params),
            "model/list" => self.rpc_model_list(),
            "modelProvider/list" => self.rpc_provider_list(),
            "skills/list" => self.rpc_skills_list(),
            "mcpServerStatus/list" => self.rpc_mcp_status_list(),
            "mcpServer/oauth/login" => self.rpc_mcp_oauth_login(params).await,
            "config/read" => self.rpc_config_read(),
            "config/value/write" => self.rpc_config_write_single(params),
            "config/batchWrite" => self.rpc_config_write_batch(params),
            "account/read" => self.rpc_account_read(),
            "account/login/start" => self.rpc_account_login_start(params).await,
            "account/logout" => self.rpc_account_logout(params),
            "account/rateLimits/read" => self.rpc_account_rate_limits(),
            "fuzzyFileSearch" => self.rpc_fuzzy_file_search(params),
            other => Err((-32601, format!("Method not found: `{other}`"))),
        }
    }

    async fn rpc_thread_start(&self, params: Value) -> Result<Value, (i64, String)> {
        let sandbox = parse_opt_field::<CodexSandboxMode>(&params, "sandbox")
            .unwrap_or(CodexSandboxMode::WorkspaceWrite);
        let approval_policy =
            parse_opt_field::<CodexApprovalPolicy>(&params, "approvalPolicy").unwrap_or_default();
        let reviewer = parse_opt_field::<CodexApprovalsReviewer>(&params, "approvalsReviewer")
            .unwrap_or_default();
        let mapped = map_codex_policy(Some(sandbox), None, Some(&approval_policy), Some(reviewer));

        let cfg_snapshot = self
            .state
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let cwd = params
            .get("cwd")
            .and_then(Value::as_str)
            .map_or_else(|| cfg_snapshot.cwd.clone(), PathBuf::from);
        let ephemeral = params
            .get("ephemeral")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let requested_model = params
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_string);

        let handle = self
            .spawn_loaded_session(None, None, cwd.clone(), mapped.mode, requested_model)
            .await?;
        let snap = handle.state_snapshot();
        let (provider_id, raw_model) = split_model_spec(&snap.active_model);
        let now_secs = Timestamp::now().as_second();

        let codex_thread = CodexThread {
            id: handle.session_id().to_string(),
            session_id: handle.session_id().to_string(),
            project_id: project_hash(&cwd),
            cli_version: env!("CARGO_PKG_VERSION").to_string(),
            created_at: now_secs,
            updated_at: now_secs,
            cwd: cwd.to_string_lossy().into_owned(),
            ephemeral,
            model_provider: provider_id.clone(),
            preview: String::new(),
            source: "appServer".to_string(),
            status: CodexThreadStatus::Idle,
            turns: Vec::new(),
            forked_from_id: None,
            name: None,
        };

        self.attach_event_forwarder(&handle);

        {
            let mut map = self
                .state
                .loaded
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.insert(
                codex_thread.id.clone(),
                LoadedThread {
                    handle,
                    thread: codex_thread.clone(),
                    approval_policy: approval_policy.clone(),
                    approvals_reviewer: reviewer,
                    model: raw_model.clone(),
                },
            );
        }

        self.emit_notification("thread/started", json!({ "thread": codex_thread }));
        if let Some(w) = mapped.warning {
            self.emit_notification("configWarning", serde_json::to_value(w).unwrap_or_default());
        }

        Ok(json!({
            "approvalPolicy": approval_policy,
            "approvalsReviewer": reviewer,
            "cwd": cwd.to_string_lossy(),
            "model": raw_model,
            "modelProvider": provider_id,
            "sandbox": sandbox_policy_from_mode(sandbox),
            "thread": codex_thread,
        }))
    }

    async fn rpc_thread_resume(&self, params: Value) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        let sandbox = parse_opt_field::<CodexSandboxMode>(&params, "sandbox")
            .unwrap_or(CodexSandboxMode::WorkspaceWrite);
        let approval_policy =
            parse_opt_field::<CodexApprovalPolicy>(&params, "approvalPolicy").unwrap_or_default();
        let reviewer = parse_opt_field::<CodexApprovalsReviewer>(&params, "approvalsReviewer")
            .unwrap_or_default();
        let mapped = map_codex_policy(Some(sandbox), None, Some(&approval_policy), Some(reviewer));

        if let Some(w) = mapped.warning {
            self.emit_notification("configWarning", serde_json::to_value(w).unwrap_or_default());
        }

        if let Some(existing) = self
            .state
            .loaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&thread_id)
        {
            let (provider_id, raw_model) = split_model_spec(&existing.model);
            return Ok(json!({
                "approvalPolicy": approval_policy,
                "approvalsReviewer": reviewer,
                "cwd": existing.thread.cwd,
                "model": raw_model,
                "modelProvider": provider_id,
                "sandbox": sandbox_policy_from_mode(sandbox),
                "thread": existing.thread,
            }));
        }

        let cfg_snapshot = self
            .state
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let handle = self
            .spawn_loaded_session(
                Some(thread_id.clone()),
                None,
                cfg_snapshot.cwd.clone(),
                mapped.mode,
                None,
            )
            .await?;
        self.attach_event_forwarder(&handle);
        let snap = handle.state_snapshot();
        let (provider_id, raw_model) = split_model_spec(&snap.active_model);
        let now_secs = Timestamp::now().as_second();
        let codex_thread = CodexThread {
            id: thread_id.clone(),
            session_id: thread_id.clone(),
            project_id: project_hash(&snap.cwd),
            cli_version: env!("CARGO_PKG_VERSION").to_string(),
            created_at: now_secs,
            updated_at: now_secs,
            cwd: snap.cwd.to_string_lossy().into_owned(),
            ephemeral: false,
            model_provider: provider_id.clone(),
            preview: String::new(),
            source: "appServer".to_string(),
            status: CodexThreadStatus::Idle,
            turns: Vec::new(),
            forked_from_id: None,
            name: None,
        };
        self.state
            .loaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                thread_id,
                LoadedThread {
                    handle,
                    thread: codex_thread.clone(),
                    approval_policy: approval_policy.clone(),
                    approvals_reviewer: reviewer,
                    model: raw_model.clone(),
                },
            );

        Ok(json!({
            "approvalPolicy": approval_policy,
            "approvalsReviewer": reviewer,
            "cwd": codex_thread.cwd,
            "model": raw_model,
            "modelProvider": provider_id,
            "sandbox": sandbox_policy_from_mode(sandbox),
            "thread": codex_thread,
        }))
    }

    async fn rpc_thread_fork(&self, params: Value) -> Result<Value, (i64, String)> {
        let parent_id = req_str(&params, "threadId")?;
        let last_turn = match params.get("lastTurnId") {
            None | Some(Value::Null) => None,
            Some(Value::String(selector)) => Some(selector.clone()),
            Some(_) => {
                return Err((
                    -32602,
                    "`lastTurnId` must be a string turn id or 1-based turn number".to_string(),
                ));
            }
        };

        // Resolve the selector against the parent rollout before writing anything, so an unknown
        // turn leaves no orphan fork behind.
        let resolved_turn = match last_turn {
            Some(selector) => {
                let state_dir = self
                    .state
                    .config
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .paths
                    .state_dir
                    .clone();
                let records = RolloutLog::read_records_readonly(&state_dir, &parent_id)
                    .map_err(storage_error_rpc)?;
                Some(resolve_turn_id(&records, &selector).map_err(storage_error_rpc)?)
            }
            None => None,
        };

        let new_id = {
            let index = self
                .state
                .state_index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.state
                .snapshots()
                .fork_session(
                    &index,
                    &parent_id,
                    resolved_turn.as_deref(),
                    Timestamp::now().as_second(),
                )
                .map_err(storage_error_rpc)?
        };

        let cfg_snapshot = self
            .state
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let handle = self
            .spawn_loaded_session(
                Some(new_id.clone()),
                Some(parent_id.clone()),
                cfg_snapshot.cwd.clone(),
                PermissionMode::Build,
                None,
            )
            .await?;
        self.attach_event_forwarder(&handle);
        let snap = handle.state_snapshot();
        let (provider_id, raw_model) = split_model_spec(&snap.active_model);
        let now_secs = Timestamp::now().as_second();
        let forked_thread = CodexThread {
            id: new_id.clone(),
            session_id: new_id.clone(),
            project_id: project_hash(&snap.cwd),
            cli_version: env!("CARGO_PKG_VERSION").to_string(),
            created_at: now_secs,
            updated_at: now_secs,
            cwd: snap.cwd.to_string_lossy().into_owned(),
            ephemeral: false,
            model_provider: provider_id.clone(),
            preview: String::new(),
            source: "appServer".to_string(),
            status: CodexThreadStatus::Idle,
            turns: Vec::new(),
            forked_from_id: Some(parent_id),
            name: None,
        };

        self.state
            .loaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                new_id,
                LoadedThread {
                    handle,
                    thread: forked_thread.clone(),
                    approval_policy: CodexApprovalPolicy::default(),
                    approvals_reviewer: CodexApprovalsReviewer::User,
                    model: raw_model.clone(),
                },
            );

        self.emit_notification("thread/started", json!({ "thread": forked_thread }));

        Ok(json!({
            "approvalPolicy": CodexApprovalPolicy::default(),
            "approvalsReviewer": CodexApprovalsReviewer::User,
            "cwd": forked_thread.cwd,
            "model": raw_model,
            "modelProvider": provider_id,
            "sandbox": sandbox_policy_from_mode(CodexSandboxMode::WorkspaceWrite),
            "thread": forked_thread,
        }))
    }

    fn rpc_thread_list(&self, params: Value) -> Result<Value, (i64, String)> {
        let archived = params
            .get("archived")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let limit = params
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(50)
            .min(200) as usize;
        let rows = self
            .state
            .state_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .list_sessions(archived, limit, 0)
            .map_err(|e| (-32603, e.to_string()))?;

        let data: Vec<CodexThread> = rows.into_iter().map(summary_to_codex_thread).collect();
        Ok(json!({ "data": data }))
    }

    fn rpc_thread_loaded_list(&self) -> Result<Value, (i64, String)> {
        let ids: Vec<String> = self
            .state
            .loaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        Ok(json!({ "data": ids }))
    }

    fn rpc_thread_read(&self, params: Value) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        if let Some(loaded) = self
            .state
            .loaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&thread_id)
        {
            return Ok(json!({ "thread": loaded.thread }));
        }
        let summary = self
            .state
            .state_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_session(&thread_id)
            .map_err(|e| (-32603, e.to_string()))?
            .ok_or_else(|| (-32602, format!("unknown thread `{thread_id}`")))?;
        Ok(json!({ "thread": summary_to_codex_thread(summary) }))
    }

    fn rpc_thread_archive(&self, params: Value, archive: bool) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        let idx = self
            .state
            .state_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        idx.set_archived(&thread_id, archive)
            .map_err(|e| (-32603, e.to_string()))?;
        if archive {
            Ok(json!({}))
        } else {
            let summary = idx
                .get_session(&thread_id)
                .map_err(|e| (-32603, e.to_string()))?
                .ok_or_else(|| (-32602, format!("unknown thread `{thread_id}`")))?;
            Ok(json!({ "thread": summary_to_codex_thread(summary) }))
        }
    }

    async fn rpc_thread_rollback(&self, params: Value) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        let target_turn_id = params
            .get("turnId")
            .or_else(|| params.get("targetTurnId"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let (handle, thread_val) = {
            let map = self
                .state
                .loaded
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = map
                .get(&thread_id)
                .ok_or_else(|| (-32602, format!("thread `{thread_id}` not loaded")))?;
            (entry.handle.clone(), entry.thread.clone())
        };
        if !target_turn_id.is_empty() {
            handle
                .send(SessionCommand::RevertTo {
                    target_id: target_turn_id,
                    scope: RevertScope::ConversationAndFiles,
                })
                .await
                .map_err(|e| (-32603, e.to_string()))?;
        }
        Ok(json!({ "thread": thread_val }))
    }

    /// `thread/compact/start`: queues `SessionCommand::Compact` on the loaded
    /// thread; completion surfaces later via the forwarded compaction events.
    async fn rpc_thread_compact_start(&self, params: Value) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        let handle = self.lookup_handle(&thread_id)?;
        handle
            .send(SessionCommand::Compact)
            .await
            .map_err(|e| (-32603, e.to_string()))?;
        Ok(json!({}))
    }

    /// `account/rateLimits/read`: live multi-account quota snapshot from the
    /// active provider driver (empty `accounts` list for deterministic drivers).
    fn rpc_account_rate_limits(&self) -> Result<Value, (i64, String)> {
        let rows = self.state.driver.account_pool_snapshot().summary_rows();
        let accounts: Vec<Value> = rows
            .iter()
            .map(|(provider, name, ratio, exhausted)| {
                json!({
                    "provider": provider,
                    "account": name,
                    "remainingRatio": ratio,
                    "exhausted": exhausted,
                })
            })
            .collect();
        let worst = rows
            .iter()
            .filter(|(_, _, _, exhausted)| !exhausted)
            .map(|(_, _, ratio, _)| *ratio)
            .fold(1.0_f64, f64::min);
        let (spend_limit, spend_window) = {
            let config = self
                .state
                .config
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                config.settings.agent.spend_limit_usd,
                config.settings.agent.spend_limit_window,
            )
        };
        // Config-driven OR term: a configured spend cap that is already reached marks the
        // session spend-control as active even while accounts still have quota. The
        // account-scoped RPC has no thread identity, so the session window conservatively
        // sums the whole ledger (may only over-report, never under-report).
        let spend_spent = spend_limit.map(|_| {
            let index = self
                .state
                .state_index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match spend_window {
                tekvra_config::SpendWindow::Session => index
                    .usage_totals_since(0)
                    .map(|t| t.cost_usd)
                    .unwrap_or_default(),
                tekvra_config::SpendWindow::Day => {
                    let now = jiff::Timestamp::now().as_second();
                    index
                        .usage_totals_since(now.div_euclid(86_400) * 86_400)
                        .map(|t| t.cost_usd)
                        .unwrap_or_default()
                }
            }
        });
        let spend_reached = match (spend_limit, spend_spent) {
            (Some(limit), Some(spent)) => spent >= limit,
            _ => false,
        };
        Ok(json!({
            "rateLimits": {
                "primaryWindow": {
                    "remainingRatio": worst,
                    "usedPercent": ((1.0 - worst) * 100.0).round() as i64,
                },
                "spendControlReached": (!rows.is_empty()
                    && rows.iter().all(|(_, _, _, exhausted)| *exhausted))
                    || spend_reached,
            },
            "accounts": accounts,
        }))
    }

    fn rpc_thread_set_name(&self, params: Value) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        let name = req_str(&params, "name")?;
        let _ = self
            .state
            .state_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_session_title(&thread_id, &name);
        if let Some(entry) = self
            .state
            .loaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(&thread_id)
        {
            entry.thread.name = Some(name);
        }
        Ok(json!({}))
    }

    async fn rpc_turn_start(&self, params: Value) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        let inputs: Vec<CodexUserInput> = params
            .get("input")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| (-32602, format!("invalid `input`: {e}")))?
            .ok_or_else(|| (-32602, "missing `input`".to_string()))?;

        let sandbox_policy = parse_opt_field::<CodexSandboxPolicy>(&params, "sandboxPolicy");
        let approval_policy = parse_opt_field::<CodexApprovalPolicy>(&params, "approvalPolicy");
        let reviewer = parse_opt_field::<CodexApprovalsReviewer>(&params, "approvalsReviewer");

        let handle = {
            let mut map = self
                .state
                .loaded
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = map
                .get_mut(&thread_id)
                .ok_or_else(|| (-32602, format!("thread `{thread_id}` is not loaded")))?;
            if let Some(ap) = &approval_policy {
                entry.approval_policy = ap.clone();
            }
            if let Some(rv) = reviewer {
                entry.approvals_reviewer = rv;
            }
            entry.handle.clone()
        };

        if sandbox_policy.is_some() || approval_policy.is_some() || reviewer.is_some() {
            let mapped = map_codex_policy(
                None,
                sandbox_policy.as_ref(),
                approval_policy.as_ref(),
                reviewer,
            );
            handle
                .send(SessionCommand::SetMode { mode: mapped.mode })
                .await
                .map_err(|e| (-32603, e.to_string()))?;
            if let Some(w) = mapped.warning {
                self.emit_notification(
                    "configWarning",
                    serde_json::to_value(w).unwrap_or_default(),
                );
            }
        }

        if let Some(model_override) = params.get("model").and_then(Value::as_str) {
            let _ = handle
                .send(SessionCommand::SwitchModel {
                    model: model_override.to_string(),
                })
                .await;
        }

        let prompt_text = extract_prompt_text(&inputs);
        let turn_stub = CodexTurn {
            id: format!("turn_{}", Uuid::now_v7().simple()),
            items: vec![CodexThreadItem::UserMessage {
                id: format!("item_{}", Uuid::now_v7().simple()),
                content: inputs,
            }],
            status: CodexTurnStatus::InProgress,
            error: None,
        };

        handle
            .send(SessionCommand::SubmitInput {
                prompt: prompt_text,
                delivery: InputDeliveryMode::Next,
                images: Vec::new(),
            })
            .await
            .map_err(|e| (-32603, e.to_string()))?;

        Ok(json!({ "turn": turn_stub }))
    }

    async fn rpc_turn_steer(&self, params: Value) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        let expected_turn_id = req_str(&params, "expectedTurnId")?;
        let inputs: Vec<CodexUserInput> = params
            .get("input")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| (-32602, e.to_string()))?
            .unwrap_or_default();
        let handle = self.lookup_handle(&thread_id)?;
        handle
            .send(SessionCommand::SubmitInput {
                prompt: extract_prompt_text(&inputs),
                delivery: InputDeliveryMode::Guide,
                images: Vec::new(),
            })
            .await
            .map_err(|e| (-32603, e.to_string()))?;
        Ok(json!({ "turnId": expected_turn_id }))
    }

    async fn rpc_turn_interrupt(&self, params: Value) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        let handle = self.lookup_handle(&thread_id)?;
        handle
            .send(SessionCommand::InterruptTurn)
            .await
            .map_err(|e| (-32603, e.to_string()))?;
        Ok(json!({}))
    }

    async fn rpc_review_start(&self, params: Value) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        let target_val = params
            .get("target")
            .cloned()
            .ok_or_else(|| (-32602, "missing `target`".to_string()))?;
        let codex_target: CodexReviewTarget =
            serde_json::from_value(target_val).map_err(|e| (-32602, e.to_string()))?;

        let core_target = match codex_target {
            CodexReviewTarget::UncommittedChanges => ReviewTarget::UncommittedChanges,
            CodexReviewTarget::BaseBranch { branch } => ReviewTarget::BaseBranch { branch },
            CodexReviewTarget::Commit { sha, .. } => ReviewTarget::Commit { sha },
        };
        let (cwd, agent_settings) = {
            let g = self
                .state
                .config
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (g.cwd.clone(), g.settings.agent.clone())
        };

        let outcome = run_code_review(
            &thread_id,
            &cwd,
            &core_target,
            &self.state.router,
            self.state.driver.as_ref(),
            &agent_settings,
        )
        .await
        .map_err(|e| (-32603, e.to_string()))?;

        let turn_id = format!("turn_rev_{}", Uuid::now_v7().simple());
        let turn = CodexTurn {
            id: turn_id,
            items: vec![CodexThreadItem::AgentMessage {
                id: format!("item_rev_{}", Uuid::now_v7().simple()),
                text: outcome.summary,
            }],
            status: CodexTurnStatus::Completed,
            error: None,
        };

        Ok(json!({
            "reviewThreadId": thread_id,
            "turn": turn,
        }))
    }

    async fn rpc_command_exec(&self, params: Value) -> Result<Value, (i64, String)> {
        let cmd_str = match params.get("command") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" "),
            _ => return Err((-32602, "missing `command`".to_string())),
        };
        let cfg = self
            .state
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let cwd = params
            .get("cwd")
            .and_then(Value::as_str)
            .map_or_else(|| cfg.cwd.clone(), PathBuf::from);
        let timeout_ms = params
            .get("timeoutMs")
            .and_then(Value::as_u64)
            .unwrap_or(10_000);
        let out = self
            .state
            .pty_manager
            .exec_command(
                PtyCommandRequest {
                    command: cmd_str,
                    cwd,
                    yield_time_ms: timeout_ms,
                    background: false,
                    rows: 24,
                    cols: 80,
                    conversation_id: "app_server_exec".to_string(),
                },
                &cfg.settings.agent,
                Some(&self.state.state_index),
            )
            .await
            .map_err(|e| (-32603, e.to_string()))?;

        if let ToolOutput::Terminal {
            exit_code,
            raw_output,
            ..
        } = out
        {
            Ok(json!({
                "exitCode": exit_code.unwrap_or(0),
                "stdout": raw_output,
                "stderr": "",
            }))
        } else {
            Ok(json!({ "exitCode": 0, "stdout": "", "stderr": "" }))
        }
    }

    async fn rpc_command_exec_write(&self, params: Value) -> Result<Value, (i64, String)> {
        let proc_id = req_str(&params, "processId")?;
        let chars = if let Some(b64) = params.get("deltaBase64").and_then(Value::as_str) {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| (-32602, format!("invalid deltaBase64: {e}")))?;
            String::from_utf8_lossy(&bytes).into_owned()
        } else {
            String::new()
        };
        self.state
            .pty_manager
            .write_stdin(&proc_id, &chars, 200, Some(&self.state.state_index))
            .await
            .map_err(|e| (-32603, e.to_string()))?;
        Ok(json!({}))
    }

    fn rpc_command_exec_resize(&self, params: Value) -> Result<Value, (i64, String)> {
        let proc_id = req_str(&params, "processId")?;
        let rows = params
            .get("size")
            .and_then(|s| s.get("rows"))
            .and_then(Value::as_u64)
            .unwrap_or(24) as u16;
        let cols = params
            .get("size")
            .and_then(|s| s.get("cols"))
            .and_then(Value::as_u64)
            .unwrap_or(80) as u16;
        self.state
            .pty_manager
            .resize(&proc_id, rows, cols)
            .map_err(|e| (-32603, e.to_string()))?;
        Ok(json!({}))
    }

    fn rpc_command_exec_terminate(&self, params: Value) -> Result<Value, (i64, String)> {
        let proc_id = req_str(&params, "processId")?;
        self.state
            .pty_manager
            .terminate(&proc_id)
            .map_err(|e| (-32603, e.to_string()))?;
        Ok(json!({}))
    }

    fn rpc_model_list(&self) -> Result<Value, (i64, String)> {
        let default_spec = self
            .state
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .settings
            .model
            .clone();
        let mut models = Vec::new();
        for prov in self.state.provider_registry.iter() {
            for model_id in &prov.featured_models {
                let spec = if model_id.contains('/') {
                    model_id.clone()
                } else {
                    format!("{}/{model_id}", prov.id)
                };
                let Ok((_, caps)) = self.state.provider_registry.resolve_model_spec(&spec) else {
                    continue;
                };
                let efforts: Vec<Value> = if caps.supported_efforts.is_empty() {
                    vec![json!({
                        "reasoningEffort": "medium",
                        "description": "Default balanced reasoning effort"
                    })]
                } else {
                    caps.supported_efforts
                        .iter()
                        .map(|e| {
                            json!({
                                "reasoningEffort": e,
                                "description": format!("{e} reasoning effort")
                            })
                        })
                        .collect()
                };
                let default_eff = caps
                    .supported_efforts
                    .iter()
                    .find(|e| e.as_str() == "medium")
                    .or_else(|| caps.supported_efforts.first())
                    .cloned()
                    .unwrap_or_else(|| "medium".to_string());
                models.push(json!({
                    "id": spec,
                    "model": model_id,
                    "displayName": format!("{} / {}", prov.display_name, model_id),
                    "description": format!("{} model via {}", model_id, prov.display_name),
                    "defaultReasoningEffort": default_eff,
                    "supportedReasoningEfforts": efforts,
                    "hidden": false,
                    "isDefault": spec == default_spec || model_id == &default_spec,
                }));
            }
        }
        Ok(json!({ "data": models }))
    }

    fn rpc_provider_list(&self) -> Result<Value, (i64, String)> {
        let data: Vec<Value> = self
            .state
            .provider_registry
            .iter()
            .map(|p| {
                json!({
                    "id": p.id,
                    "displayName": p.display_name,
                    "baseUrl": p.base_url,
                })
            })
            .collect();
        Ok(json!({ "data": data }))
    }

    fn rpc_skills_list(&self) -> Result<Value, (i64, String)> {
        let cfg = self
            .state
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let skills: Vec<Value> = cfg
            .skills
            .iter()
            .map(|s| {
                let is_repo = s.path.starts_with(&cfg.project_root);
                json!({
                    "name": s.name,
                    "description": s.description,
                    "path": s.path.to_string_lossy(),
                    "scope": if is_repo { "repo" } else { "user" },
                    "enabled": true,
                })
            })
            .collect();
        Ok(json!({
            "data": [{
                "cwd": cfg.cwd.to_string_lossy(),
                "errors": [],
                "skills": skills,
            }]
        }))
    }

    fn rpc_mcp_status_list(&self) -> Result<Value, (i64, String)> {
        let cfg = self
            .state
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let live_tools = self
            .state
            .mcp_gateway
            .as_ref()
            .map_or_else(Vec::new, |gw| gw.list_tools());
        let live_resources = self
            .state
            .mcp_gateway
            .as_ref()
            .map_or_else(Vec::new, |gw| gw.list_resources());
        let live_templates = self
            .state
            .mcp_gateway
            .as_ref()
            .map_or_else(Vec::new, |gw| gw.list_resource_templates());
        let live_prompts = self
            .state
            .mcp_gateway
            .as_ref()
            .map_or_else(Vec::new, |gw| gw.list_prompts());
        let auth_statuses: Vec<(String, McpAuthStatus)> = self
            .state
            .mcp_gateway
            .as_ref()
            .map_or_else(Vec::new, |gw| gw.auth_statuses());

        let mut server_names: Vec<String> = cfg.settings.mcp_servers.keys().cloned().collect();
        for desc in &live_tools {
            if !server_names.contains(&desc.server) {
                server_names.push(desc.server.clone());
            }
        }
        for server in live_resources
            .iter()
            .map(|desc| &desc.server)
            .chain(live_templates.iter().map(|desc| &desc.server))
            .chain(live_prompts.iter().map(|desc| &desc.server))
        {
            if !server_names.contains(server) {
                server_names.push(server.clone());
            }
        }
        // A server the gateway still reports an authentication state for (a sign-in that
        // changed it live) stays listed even when it advertises nothing yet.
        for (server, _) in &auth_statuses {
            if !server_names.contains(server) {
                server_names.push(server.clone());
            }
        }

        let mut data = Vec::with_capacity(server_names.len());
        for name in server_names {
            let mut tools_map = serde_json::Map::new();
            for desc in live_tools.iter().filter(|d| d.server == name) {
                let mut tool_json = serde_json::Map::new();
                tool_json.insert("name".into(), json!(desc.tool));
                tool_json.insert("description".into(), json!(desc.description));
                tool_json.insert("inputSchema".into(), desc.input_schema.clone());
                if let Some(title) = &desc.title {
                    tool_json.insert("title".into(), json!(title));
                }
                if let Some(annotations) = &desc.annotations {
                    tool_json.insert("annotations".into(), annotations.clone());
                }
                if let Some(output_schema) = &desc.output_schema {
                    tool_json.insert("outputSchema".into(), output_schema.clone());
                }
                tools_map.insert(desc.tool.clone(), Value::Object(tool_json));
            }
            // Arrays of the Codex `Resource` / `ResourceTemplate` shapes (sorted by the
            // gateway), plus the additive `prompts` array of the same kind.
            let resources: Vec<Value> = live_resources
                .iter()
                .filter(|desc| desc.server == name)
                .map(|desc| {
                    json!({
                        "uri": desc.uri,
                        "name": desc.name,
                        "description": desc.description,
                        "mimeType": desc.mime_type,
                        "size": Value::Null,
                    })
                })
                .collect();
            let resource_templates: Vec<Value> = live_templates
                .iter()
                .filter(|desc| desc.server == name)
                .map(|desc| {
                    json!({
                        "uriTemplate": desc.uri_template,
                        "name": desc.name,
                        "description": desc.description,
                        "mimeType": desc.mime_type,
                    })
                })
                .collect();
            let prompts: Vec<Value> = live_prompts
                .iter()
                .filter(|desc| desc.server == name)
                .map(|desc| {
                    json!({
                        "name": desc.name,
                        "description": desc.description,
                        "arguments": desc.arguments,
                    })
                })
                .collect();
            data.push(json!({
                "name": name,
                "authStatus": auth_statuses
                    .iter()
                    .find(|(server, _)| server == &name)
                    .map_or("unsupported", |(_, status)| status.wire_name()),
                "tools": Value::Object(tools_map),
                "resources": resources,
                "resourceTemplates": resource_templates,
                "prompts": prompts,
            }));
        }
        Ok(json!({ "data": data }))
    }

    /// `mcpServer/oauth/login` (Codex v2): starts the browser sign-in for HTTP server `name`,
    /// answers `{ authorizationUrl, loginId }` as soon as the URL exists (a JSON-RPC error when
    /// the server is unknown or discovery fails first), and reports the outcome of the sign-in
    /// and live reconnect to this connection through `mcpServer/oauthLogin/completed`.
    async fn rpc_mcp_oauth_login(&self, params: Value) -> Result<Value, (i64, String)> {
        let invalid = |message: &str| (-32602, format!("Invalid params: {message}"));
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| invalid("`name` must be a non-empty string"))?
            .to_string();
        let scopes = match params.get("scopes") {
            None | Some(Value::Null) => None,
            Some(Value::Array(items)) => Some(
                items
                    .iter()
                    .map(|item| {
                        item.as_str()
                            .map(str::to_string)
                            .ok_or_else(|| invalid("`scopes` must be an array of strings"))
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            ),
            Some(_) => return Err(invalid("`scopes` must be an array of strings")),
        };
        let timeout_secs = match params.get("timeoutSecs") {
            None | Some(Value::Null) => 300,
            Some(Value::Number(n)) => n
                .as_u64()
                .filter(|s| *s > 0)
                .ok_or_else(|| invalid("`timeoutSecs` must be a positive integer"))?,
            Some(_) => return Err(invalid("`timeoutSecs` must be a positive integer")),
        };
        let gateway = self.state.mcp_gateway.clone().ok_or_else(|| {
            (
                -32602,
                format!("MCP server `{name}` is not configured or is disabled"),
            )
        })?;
        let login_id = Uuid::now_v7().to_string();
        // The URL hand-off: `on_url` resolves it with `Ok`; a failure before any URL exists
        // resolves it with the error so the request itself can report it.
        let (url_tx, url_rx) = oneshot::channel::<Result<String, String>>();
        let url_tx = Arc::new(std::sync::Mutex::new(Some(url_tx)));
        let out_tx = self.out_tx.clone();
        let task_name = name.clone();
        let task_login_id = login_id.clone();
        tokio::spawn(async move {
            let on_url: tekvra_tools::AuthorizationUrlSink = {
                let url_tx = Arc::clone(&url_tx);
                Box::new(move |url| {
                    if let Some(tx) = url_tx
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take()
                    {
                        let _ = tx.send(Ok(url.to_string()));
                    }
                })
            };
            let result = gateway
                .login_server(
                    &task_name,
                    scopes,
                    std::time::Duration::from_secs(timeout_secs),
                    Some(on_url),
                )
                .await;
            let error = result.err().map(|err| err.to_string());
            if let Some(message) = &error {
                let pending = url_tx
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                if let Some(tx) = pending {
                    // No authorization URL was ever produced: the request itself reports this
                    // failure and no completion notification follows.
                    let _ = tx.send(Err(message.clone()));
                    return;
                }
            }
            emit_notif_raw(
                &out_tx,
                "mcpServer/oauthLogin/completed",
                json!({
                    "name": task_name,
                    "success": error.is_none(),
                    "error": error,
                    "loginId": task_login_id,
                }),
            );
        });
        let authorization_url = match url_rx.await {
            Ok(Ok(url)) => url,
            Ok(Err(err)) => return Err((-32603, err)),
            Err(_) => {
                return Err((
                    -32603,
                    format!("MCP login for `{name}` ended before an authorization URL existed"),
                ));
            }
        };
        Ok(json!({
            "authorizationUrl": authorization_url,
            "loginId": login_id,
        }))
    }

    fn rpc_config_read(&self) -> Result<Value, (i64, String)> {
        let cfg = self
            .state
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let config_json = serde_json::to_value(&cfg.settings).unwrap_or_else(|_| json!({}));
        Ok(json!({
            "config": config_json,
            "origins": {},
        }))
    }

    fn rpc_config_write_single(&self, params: Value) -> Result<Value, (i64, String)> {
        let key_path = req_str(&params, "keyPath")?;
        let value = params.get("value").cloned().unwrap_or(Value::Null);
        let merge_strategy = parse_merge_strategy(params.get("mergeStrategy"))?;
        self.apply_config_edits(&[ConfigEdit {
            key_path,
            value,
            merge_strategy,
        }])
    }

    fn rpc_config_write_batch(&self, params: Value) -> Result<Value, (i64, String)> {
        let Some(items) = params.get("edits").and_then(Value::as_array) else {
            return Err((
                -32602,
                "Invalid params: `edits` must be an array".to_string(),
            ));
        };
        let mut edits = Vec::with_capacity(items.len());
        for item in items {
            let key_path = item
                .get("keyPath")
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| {
                    (
                        -32602,
                        "Invalid params: every edit requires a string `keyPath`".to_string(),
                    )
                })?;
            let value = item.get("value").cloned().unwrap_or(Value::Null);
            let merge_strategy = parse_merge_strategy(item.get("mergeStrategy"))?;
            edits.push(ConfigEdit {
                key_path,
                value,
                merge_strategy,
            });
        }
        self.apply_config_edits(&edits)
    }

    fn apply_config_edits(&self, edits: &[ConfigEdit]) -> Result<Value, (i64, String)> {
        let mut cfg = self
            .state
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let file_path = cfg.paths.global_config_dir.join("tekvra.toml");
        let response = json!({
            "filePath": file_path.to_string_lossy(),
            "status": "ok",
            "version": CURRENT_CONFIG_VERSION.to_string(),
        });
        if edits.is_empty() {
            return Ok(response);
        }
        let existing = match fs::read_to_string(&file_path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                format!("version = {CURRENT_CONFIG_VERSION}\n")
            }
            Err(err) => {
                return Err((
                    -32603,
                    format!("failed I/O on `{}`: {err}", file_path.display()),
                ));
            }
        };
        let mut doc = existing.parse::<toml_edit::DocumentMut>().map_err(|err| {
            (
                -32603,
                format!("invalid TOML in `{}`: {err}", file_path.display()),
            )
        })?;
        for edit in edits {
            let value = json_to_toml_value(&edit.value, &edit.key_path)?;
            apply_document_edit(&mut doc, &edit.key_path, value, edit.merge_strategy)?;
        }
        let serialized = doc.to_string();
        let key_list = edits
            .iter()
            .map(|edit| edit.key_path.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let validated = toml::from_str::<TekvraToml>(&serialized).map_err(|err| {
            (
                -32602,
                format!("invalid configuration for `{key_list}`: {err}"),
            )
        })?;
        write_atomic_preserving(&file_path, &serialized).map_err(|err| {
            (
                -32603,
                format!("failed I/O on `{}`: {err}", file_path.display()),
            )
        })?;
        if edits.iter().any(|edit| edit.key_path == "model") {
            cfg.settings.model = validated.model;
        }
        Ok(response)
    }

    fn rpc_account_read(&self) -> Result<Value, (i64, String)> {
        let state_dir = self
            .state
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .paths
            .state_dir
            .clone();
        let store = CredentialStore::load(&state_dir).map_err(|e| (-32603, e.to_string()))?;
        let openai_accounts = store.list_for_provider("openai");
        let has_env_key = std::env::var("OPENAI_API_KEY")
            .ok()
            .is_some_and(|key| !key.trim().is_empty());
        let oauth_account = openai_accounts
            .iter()
            .find(|account| is_oauth_credential(account));
        let account = if let Some(stored) = oauth_account {
            json!({
                "type": "chatgpt",
                "email": Value::Null,
                "planType": stored.plan_type.as_deref().unwrap_or("unknown"),
            })
        } else if !openai_accounts.is_empty() || has_env_key {
            json!({ "type": "apiKey" })
        } else {
            Value::Null
        };
        Ok(json!({
            "requiresOpenaiAuth": openai_accounts.is_empty() && !has_env_key,
            "account": account,
        }))
    }

    async fn rpc_account_login_start(&self, params: Value) -> Result<Value, (i64, String)> {
        let invalid = |message: String| (-32602, format!("Invalid params: {message}"));
        let provider = params
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("openai");
        let login_type = params.get("type").and_then(Value::as_str);
        let api_key = params
            .get("apiKey")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|key| !key.is_empty());
        let timeout_secs = parse_login_timeout_secs(&params)?;
        let device_code_hint = if login_type == Some("chatgptDeviceCode") {
            " --device-code"
        } else {
            ""
        };
        if provider != "openai" {
            return Err(invalid(format!(
                "provider `{provider}` is not supported by the app-server; run `tekvra auth login {provider}{device_code_hint}`"
            )));
        }
        match login_type {
            Some("chatgptDeviceCode") => {
                return Err(invalid(
                    "`chatgptDeviceCode` logins are not supported by the app-server; run `tekvra auth login openai --device-code`"
                        .to_string(),
                ));
            }
            Some("apiKey") => {
                let key = api_key.ok_or_else(|| {
                    invalid("`type: \"apiKey\"` requires a non-empty `apiKey`".to_string())
                })?;
                self.store_account_api_key(key)?;
                return Ok(json!({ "type": "apiKey" }));
            }
            Some("chatgpt") => {
                if api_key.is_some() {
                    return Err(invalid(
                        "`type: \"chatgpt\"` cannot be combined with `apiKey`".to_string(),
                    ));
                }
            }
            Some(other) => return Err(invalid(format!("unknown login `type` `{other}`"))),
            None => {
                if let Some(key) = api_key {
                    self.store_account_api_key(key)?;
                    return Ok(json!({ "type": "apiKey" }));
                }
            }
        }

        let endpoints = match self.state.login_endpoints.clone() {
            Some(endpoints) => endpoints,
            None => OAuthProviderEndpoints::for_provider("openai")
                .map_err(|err| (-32603, err.to_string()))?,
        };
        let http = build_oauth_http_client(&endpoints.token_url)
            .map_err(|err| (-32603, err.to_string()))?;
        let (verifier, challenge) = generate_pkce_pair();
        let (listener, auth_url) = LoopbackOAuthListener::bind(
            &endpoints.authorize_url,
            &endpoints.client_id,
            &challenge,
            Some(&endpoints.scope),
            &[],
        )
        .await
        .map_err(|err| (-32603, err.to_string()))?;
        let redirect_uri = listener.redirect_uri().to_string();
        let state_dir = self
            .state
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .paths
            .state_dir
            .clone();
        let login_id = Uuid::now_v7().to_string();
        let notification_id = login_id.clone();
        let out_tx = self.out_tx.clone();
        tokio::spawn(async move {
            let outcome = match tokio::time::timeout(
                std::time::Duration::from_secs(timeout_secs),
                listener.accept_authorization_code(),
            )
            .await
            {
                Err(_) => Err(format!("sign-in timed out after {timeout_secs} seconds")),
                Ok(Err(err)) => Err(err.to_string()),
                Ok(Ok(code)) => {
                    let exchange = exchange_oauth_token(
                        &http,
                        &endpoints.token_url,
                        "openai",
                        "default",
                        &[
                            ("grant_type", "authorization_code"),
                            ("code", &code),
                            ("redirect_uri", &redirect_uri),
                            ("client_id", &endpoints.client_id),
                            ("code_verifier", &verifier),
                        ],
                        Timestamp::now().as_second(),
                    )
                    .await;
                    match exchange {
                        Ok(account) => CredentialStore::load(&state_dir)
                            .and_then(|mut store| store.upsert(account))
                            .map_err(|err| err.to_string()),
                        Err(err) => Err(err.to_string()),
                    }
                }
            };
            let (success, error) = match outcome {
                Ok(()) => (true, None),
                Err(message) => (false, Some(message)),
            };
            emit_notif_raw(
                &out_tx,
                "account/login/completed",
                json!({
                    "loginId": notification_id,
                    "success": success,
                    "error": error,
                }),
            );
        });
        Ok(json!({
            "type": "chatgpt",
            "loginId": login_id,
            "authUrl": auth_url,
        }))
    }

    fn store_account_api_key(&self, api_key: &str) -> Result<(), (i64, String)> {
        let state_dir = self
            .state
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .paths
            .state_dir
            .clone();
        let mut store = CredentialStore::load(&state_dir).map_err(|e| (-32603, e.to_string()))?;
        store
            .upsert(StoredOAuthAccount {
                provider: "openai".to_string(),
                account_name: "default".to_string(),
                account_id: None,
                plan_type: None,
                access_token: SecretToken::new(api_key),
                refresh_token: None,
                expires_at_epoch_secs: None,
                remaining_quota_ratio: 1.0,
            })
            .map_err(|e| (-32603, e.to_string()))
    }

    fn rpc_account_logout(&self, params: Value) -> Result<Value, (i64, String)> {
        let state_dir = self
            .state
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .paths
            .state_dir
            .clone();
        let provider = params
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("openai");
        let account_name = params
            .get("account")
            .and_then(Value::as_str)
            .unwrap_or("default");
        let mut store = CredentialStore::load(&state_dir).map_err(|e| (-32603, e.to_string()))?;
        // The in-memory view is derived from the store on every read, so only a successful
        // write can change what `account/read` reports.
        store
            .remove(provider, account_name)
            .map_err(|e| (-32603, e.to_string()))?;
        Ok(json!({}))
    }

    fn rpc_fuzzy_file_search(&self, params: Value) -> Result<Value, (i64, String)> {
        let query = req_str(&params, "query")?;
        let roots: Vec<String> = params
            .get("roots")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| (-32602, e.to_string()))?
            .unwrap_or_default();
        let out = fuzzy_file_search(&query, &roots, 100);
        serde_json::to_value(out).map_err(|e| (-32603, e.to_string()))
    }

    fn lookup_handle(&self, thread_id: &str) -> Result<SessionHandle, (i64, String)> {
        self.state
            .loaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(thread_id)
            .map(|e| e.handle.clone())
            .ok_or_else(|| (-32602, format!("thread `{thread_id}` is not loaded")))
    }

    async fn spawn_loaded_session(
        &self,
        session_id: Option<String>,
        parent_session_id: Option<String>,
        workspace_root: PathBuf,
        initial_mode: PermissionMode,
        model_override: Option<String>,
    ) -> Result<SessionHandle, (i64, String)> {
        let mut cfg = self
            .state
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        cfg.settings.agent.default_mode = initial_mode;
        if let Some(m) = model_override {
            cfg.settings.model = m;
        }
        let state_dir = cfg.paths.state_dir.clone();
        spawn_session(SessionBootstrap {
            session_id,
            parent_session_id,
            workspace_root,
            state_dir,
            config: cfg,
            router: self.state.router.clone(),
            driver: Arc::clone(&self.state.driver),
            state_index: Some(Arc::clone(&self.state.state_index)),
            compaction: CompactionConfig::default(),
            mcp_gateway: self.state.mcp_gateway.clone(),
            plugin_executor: self.state.plugin_executor.clone(),
            extra_plugin_tools: self.state.extra_plugin_tools.clone(),
            allow_subagents: true,
            subagent_depth: 0,
            max_agent_turns: None,
            tool_scope: tekvra_tools::ToolScope::default(),
            read_stamps: None,
        })
        .map_err(|e| (-32603, e.to_string()))
    }

    #[allow(clippy::too_many_lines)]
    fn attach_event_forwarder(&self, handle: &SessionHandle) {
        let mut rx = handle.subscribe();
        let out_tx = self.out_tx.clone();
        let pending_rpcs = Arc::clone(&self.pending_client_rpcs);
        let handle_for_replies = handle.clone();
        let forwarder_config = Arc::clone(&self.state.config);
        let forwarder_state_index = Arc::clone(&self.state.state_index);

        tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                let now_ms = Timestamp::now().as_millisecond();
                match ev {
                    SessionEvent::TurnStarted { thread_id, turn_id } => {
                        emit_notif_raw(
                            &out_tx,
                            "turn/started",
                            json!({
                                "threadId": thread_id,
                                "turn": {
                                    "id": turn_id,
                                    "items": [],
                                    "status": "inProgress",
                                }
                            }),
                        );
                    }
                    SessionEvent::ItemStarted {
                        thread_id,
                        turn_id,
                        item_id,
                        kind,
                    } => {
                        let item = stub_thread_item(&item_id, &kind);
                        emit_notif_raw(
                            &out_tx,
                            "item/started",
                            json!({
                                "threadId": thread_id,
                                "turnId": turn_id,
                                "item": item,
                                "startedAtMs": now_ms,
                            }),
                        );
                    }
                    SessionEvent::ItemDelta {
                        thread_id,
                        turn_id,
                        item_id,
                        channel,
                        delta,
                    } => match channel.as_str() {
                        "reasoning_summary" => emit_notif_raw(
                            &out_tx,
                            "item/reasoning/summaryTextDelta",
                            json!({
                                "threadId": thread_id,
                                "turnId": turn_id,
                                "itemId": item_id,
                                "summaryIndex": 0,
                                "delta": delta,
                            }),
                        ),
                        "terminal_output" => emit_notif_raw(
                            &out_tx,
                            "item/commandExecution/outputDelta",
                            json!({
                                "threadId": thread_id,
                                "turnId": turn_id,
                                "itemId": item_id,
                                "delta": delta,
                            }),
                        ),
                        _ => emit_notif_raw(
                            &out_tx,
                            "item/agentMessage/delta",
                            json!({
                                "threadId": thread_id,
                                "turnId": turn_id,
                                "itemId": item_id,
                                "delta": delta,
                            }),
                        ),
                    },
                    SessionEvent::ItemCompleted {
                        thread_id,
                        turn_id,
                        item_id,
                        text,
                        tool_output,
                    } => {
                        let item = completed_thread_item(&item_id, &text, tool_output.as_ref());
                        emit_notif_raw(
                            &out_tx,
                            "item/completed",
                            json!({
                                "threadId": thread_id,
                                "turnId": turn_id,
                                "item": item,
                                "completedAtMs": now_ms,
                            }),
                        );
                    }
                    SessionEvent::DiffUpdated {
                        thread_id,
                        turn_id,
                        files,
                    } => {
                        let joined = files
                            .iter()
                            .map(|f| f.unified_diff.as_str())
                            .collect::<Vec<_>>()
                            .join("\n");
                        emit_notif_raw(
                            &out_tx,
                            "turn/diff/updated",
                            json!({
                                "threadId": thread_id,
                                "turnId": turn_id,
                                "diff": joined,
                            }),
                        );
                    }
                    SessionEvent::PlanUpdated {
                        thread_id,
                        turn_id,
                        markdown,
                    } => {
                        let steps: Vec<Value> = markdown
                            .lines()
                            .map(str::trim)
                            .filter(|l| !l.is_empty() && !l.starts_with('#'))
                            .map(|l| {
                                json!({
                                    "step": l.trim_start_matches("- ").trim_start_matches("* "),
                                    "status": "inProgress",
                                })
                            })
                            .collect();
                        emit_notif_raw(
                            &out_tx,
                            "turn/plan/updated",
                            json!({
                                "threadId": thread_id,
                                "turnId": turn_id,
                                "explanation": markdown,
                                "plan": steps,
                            }),
                        );
                    }
                    SessionEvent::TokenUsageUpdated {
                        thread_id,
                        turn_id,
                        usage,
                    } => {
                        let total_toks = usage.input_tokens + usage.output_tokens;
                        let breakdown = json!({
                            "inputTokens": usage.input_tokens,
                            "cachedInputTokens": usage.cached_input_tokens,
                            "outputTokens": usage.output_tokens,
                            "reasoningOutputTokens": usage.reasoning_tokens,
                            "totalTokens": total_toks,
                        });
                        // Live remaining-budget surface for a configured spend cap.
                        let (spend_limit, spend_window) = {
                            let config = forwarder_config
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            (
                                config.settings.agent.spend_limit_usd,
                                config.settings.agent.spend_limit_window,
                            )
                        };
                        let remaining_budget = spend_limit.map(|limit| {
                            let spent = {
                                let index = forwarder_state_index
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                match spend_window {
                                    tekvra_config::SpendWindow::Session => index
                                        .session_usage_totals(&thread_id)
                                        .map(|t| t.cost_usd)
                                        .unwrap_or_default(),
                                    tekvra_config::SpendWindow::Day => {
                                        let now = jiff::Timestamp::now().as_second();
                                        index
                                            .usage_totals_since(now.div_euclid(86_400) * 86_400)
                                            .map(|t| t.cost_usd)
                                            .unwrap_or_default()
                                    }
                                }
                            };
                            json!({
                                "limitUsd": limit,
                                "spentUsd": spent,
                                "remainingUsd": (limit - spent).max(0.0),
                            })
                        });
                        emit_notif_raw(
                            &out_tx,
                            "thread/tokenUsage/updated",
                            json!({
                                "threadId": thread_id,
                                "turnId": turn_id,
                                "tokenUsage": {
                                    "last": breakdown,
                                    "total": breakdown,
                                    "remainingBudget": remaining_budget,
                                }
                            }),
                        );
                    }
                    SessionEvent::TurnRefused { thread_id, reason } => {
                        emit_notif_raw(
                            &out_tx,
                            "turn/refused",
                            json!({
                                "threadId": thread_id,
                                "reason": reason,
                            }),
                        );
                    }
                    SessionEvent::ApprovalRequested {
                        thread_id,
                        turn_id,
                        prompt,
                    } => {
                        let tx_clone = out_tx.clone();
                        let map_clone = Arc::clone(&pending_rpcs);
                        let h_clone = handle_for_replies.clone();
                        tokio::spawn(async move {
                            let is_file = matches!(
                                prompt.tool_name.as_str(),
                                "apply_patch" | "file_write" | "file_edit"
                            );
                            let (rpc_method, req_params) = if is_file {
                                let p = FileChangeRequestApprovalParams {
                                    thread_id,
                                    turn_id,
                                    item_id: prompt.item_id.clone(),
                                    started_at_ms: now_ms,
                                    reason: Some(prompt.summary.clone()),
                                    grant_root: prompt
                                        .cwd
                                        .as_ref()
                                        .map(|c| c.to_string_lossy().into_owned()),
                                };
                                (
                                    "item/fileChange/requestApproval",
                                    serde_json::to_value(p).unwrap_or_default(),
                                )
                            } else {
                                let p = CommandExecutionRequestApprovalParams {
                                    thread_id,
                                    turn_id,
                                    item_id: prompt.item_id.clone(),
                                    started_at_ms: now_ms,
                                    approval_id: Some(prompt.approval_id.clone()),
                                    command: Some(prompt.summary.clone()),
                                    cwd: prompt
                                        .cwd
                                        .as_ref()
                                        .map(|c| c.to_string_lossy().into_owned()),
                                    reason: Some(format!(
                                        "Tool `{}` requires approval",
                                        prompt.tool_name
                                    )),
                                };
                                (
                                    "item/commandExecution/requestApproval",
                                    serde_json::to_value(p).unwrap_or_default(),
                                )
                            };

                            let client_reply =
                                send_server_request(&tx_clone, &map_clone, rpc_method, req_params)
                                    .await;
                            let decision_str = client_reply
                                .get("decision")
                                .and_then(Value::as_str)
                                .unwrap_or("decline");
                            let resolution = match decision_str {
                                "accept" => ApprovalResolution::Approve {
                                    scope: prompt.ladder.first().map(|r| r.scope.clone()),
                                    lifetime: GrantLifetime::Once,
                                    confirmed_broad: false,
                                },
                                "acceptForSession" => ApprovalResolution::Approve {
                                    scope: prompt.ladder.first().map(|r| r.scope.clone()),
                                    lifetime: GrantLifetime::Conversation,
                                    confirmed_broad: true,
                                },
                                _ => ApprovalResolution::Deny {
                                    reason: Some(format!("Client decision: {decision_str}")),
                                },
                            };
                            let _ = h_clone
                                .send(SessionCommand::ResolveApproval {
                                    approval_id: prompt.approval_id,
                                    resolution,
                                })
                                .await;
                        });
                    }
                    SessionEvent::UserInputRequested {
                        thread_id,
                        turn_id,
                        item_id,
                        questions,
                    } => {
                        let tx_clone = out_tx.clone();
                        let map_clone = Arc::clone(&pending_rpcs);
                        let h_clone = handle_for_replies.clone();
                        tokio::spawn(async move {
                            let req_payload = ToolRequestUserInputParams {
                                thread_id,
                                turn_id,
                                item_id: item_id.clone(),
                                is_blocking: true,
                                questions: questions
                                    .into_iter()
                                    .map(|(qid, qtext)| ToolUserInputQuestion {
                                        id: qid.clone(),
                                        header: qid,
                                        question: qtext,
                                    })
                                    .collect(),
                            };
                            let reply = send_server_request(
                                &tx_clone,
                                &map_clone,
                                "item/tool/requestUserInput",
                                serde_json::to_value(req_payload).unwrap_or_default(),
                            )
                            .await;
                            let mut parsed_answers: BTreeMap<String, Vec<String>> = BTreeMap::new();
                            if let Some(ans_obj) = reply.get("answers").and_then(Value::as_object) {
                                for (qid, val) in ans_obj {
                                    if let Some(arr) = val
                                        .get("answers")
                                        .and_then(Value::as_array)
                                        .or_else(|| val.as_array())
                                    {
                                        parsed_answers.insert(
                                            qid.clone(),
                                            arr.iter()
                                                .filter_map(Value::as_str)
                                                .map(str::to_string)
                                                .collect(),
                                        );
                                    }
                                }
                            }
                            let _ = h_clone
                                .send(SessionCommand::ResolveUserInput {
                                    item_id,
                                    answers: parsed_answers,
                                })
                                .await;
                        });
                    }
                    SessionEvent::ConfigWarning { summary, details } => {
                        emit_notif_raw(
                            &out_tx,
                            "configWarning",
                            json!({
                                "summary": summary,
                                "details": details,
                            }),
                        );
                    }
                    SessionEvent::TurnCompleted {
                        thread_id,
                        turn_id,
                        status,
                        error,
                    } => {
                        emit_notif_raw(
                            &out_tx,
                            "turn/completed",
                            json!({
                                "threadId": thread_id,
                                "turn": {
                                    "id": turn_id,
                                    "items": [],
                                    "status": status,
                                    "error": error.map(|m| json!({ "message": m })),
                                }
                            }),
                        );
                    }
                    SessionEvent::McpProgress {
                        thread_id,
                        turn_id,
                        server,
                        tool,
                        progress,
                        total,
                        message,
                    } => {
                        // Live progress only: forwarded to clients, never written to the rollout.
                        emit_notif_raw(
                            &out_tx,
                            "mcp/progress",
                            json!({
                                "threadId": thread_id,
                                "turnId": turn_id,
                                "server": server,
                                "tool": tool,
                                "progress": progress,
                                "total": total,
                                "message": message,
                            }),
                        );
                    }
                    _ => {}
                }
            }
        });
    }

    fn emit_notification(&self, method: &str, params: Value) {
        emit_notif_raw(&self.out_tx, method, params);
    }

    fn send_result(&self, id: JsonRpcId, result: Value) {
        let resp = JsonRpcResponse {
            jsonrpc: Some("2.0".to_string()),
            id,
            result,
        };
        if let Ok(line) = serde_json::to_string(&resp) {
            let _ = self.out_tx.send(line);
        }
    }

    fn send_error(&self, id: JsonRpcId, code: i64, message: String) {
        let resp = JsonRpcErrorResponse {
            jsonrpc: Some("2.0".to_string()),
            id,
            error: JsonRpcErrorBody {
                code,
                message,
                data: None,
            },
        };
        if let Ok(line) = serde_json::to_string(&resp) {
            let _ = self.out_tx.send(line);
        }
    }
}

async fn send_server_request(
    out_tx: &mpsc::UnboundedSender<String>,
    pending_map: &PendingClientRpcMap,
    method: &str,
    params: Value,
) -> Value {
    let req_id = JsonRpcId::String(format!("srv_req_{}", Uuid::now_v7().simple()));
    let (tx, rx) = oneshot::channel();
    pending_map
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(req_id.clone(), tx);

    let frame = JsonRpcRequest {
        jsonrpc: Some("2.0".to_string()),
        id: req_id,
        method: method.to_string(),
        params: Some(params),
    };
    if let Ok(line) = serde_json::to_string(&frame) {
        let _ = out_tx.send(line);
    }
    rx.await.unwrap_or(Value::Null)
}

fn emit_notif_raw(out_tx: &mpsc::UnboundedSender<String>, method: &str, params: Value) {
    let frame = JsonRpcNotification {
        jsonrpc: Some("2.0".to_string()),
        method: method.to_string(),
        params: Some(params),
    };
    if let Ok(line) = serde_json::to_string(&frame) {
        let _ = out_tx.send(line);
    }
}

fn stub_thread_item(item_id: &str, kind: &str) -> CodexThreadItem {
    match kind {
        "reasoning" => CodexThreadItem::Reasoning {
            id: item_id.to_string(),
            summary: Vec::new(),
            content: Vec::new(),
        },
        "plan" => CodexThreadItem::Plan {
            id: item_id.to_string(),
            text: String::new(),
        },
        "tool_call" => CodexThreadItem::CommandExecution {
            id: item_id.to_string(),
            command: String::new(),
            cwd: ".".to_string(),
            command_actions: Vec::new(),
            status: CodexItemExecutionStatus::InProgress,
            aggregated_output: None,
            exit_code: None,
        },
        _ => CodexThreadItem::AgentMessage {
            id: item_id.to_string(),
            text: String::new(),
        },
    }
}

fn completed_thread_item(
    item_id: &str,
    text: &str,
    tool_output: Option<&ToolOutput>,
) -> CodexThreadItem {
    match tool_output {
        Some(ToolOutput::Terminal {
            command,
            exit_code,
            filtered_output,
            ..
        }) => CodexThreadItem::CommandExecution {
            id: item_id.to_string(),
            command: command.clone(),
            cwd: ".".to_string(),
            command_actions: Vec::new(),
            status: if exit_code.unwrap_or(0) == 0 {
                CodexItemExecutionStatus::Completed
            } else {
                CodexItemExecutionStatus::Failed
            },
            aggregated_output: Some(filtered_output.clone()),
            exit_code: *exit_code,
        },
        Some(ToolOutput::Diff { files, .. }) => CodexThreadItem::FileChange {
            id: item_id.to_string(),
            changes: files
                .iter()
                .map(|f| CodexFileUpdateChange {
                    path: f.path.to_string_lossy().into_owned(),
                    diff: f.unified_diff.clone(),
                    kind: json!({ "type": format!("{:?}", f.change_kind).to_ascii_lowercase() }),
                })
                .collect(),
            status: CodexItemExecutionStatus::Completed,
        },
        Some(ToolOutput::Plan { markdown, .. }) => CodexThreadItem::Plan {
            id: item_id.to_string(),
            text: markdown.clone(),
        },
        _ => CodexThreadItem::AgentMessage {
            id: item_id.to_string(),
            text: text.to_string(),
        },
    }
}

fn req_str(params: &Value, key: &str) -> Result<String, (i64, String)> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| (-32602, format!("missing string parameter `{key}`")))
}

/// Maps a storage failure to a JSON-RPC code: missing session/turn selectors are invalid params,
/// every other storage failure is an internal error.
fn storage_error_rpc(err: StorageError) -> (i64, String) {
    let code = match &err {
        StorageError::SessionNotFound { .. }
        | StorageError::TurnNotFound { .. }
        | StorageError::TurnOutOfRange { .. } => -32602,
        _ => -32603,
    };
    (code, err.to_string())
}

/// Default `account/login/start` wait for the browser callback.
const ACCOUNT_LOGIN_TIMEOUT_SECS: u64 = 300;

fn parse_login_timeout_secs(params: &Value) -> Result<u64, (i64, String)> {
    match params.get("timeoutSecs") {
        None | Some(Value::Null) => Ok(ACCOUNT_LOGIN_TIMEOUT_SECS),
        Some(Value::Number(secs)) => secs.as_u64().filter(|secs| *secs > 0).ok_or_else(|| {
            (
                -32602,
                "Invalid params: `timeoutSecs` must be a positive integer".to_string(),
            )
        }),
        Some(_) => Err((
            -32602,
            "Invalid params: `timeoutSecs` must be a positive integer".to_string(),
        )),
    }
}

/// A stored credential is an OAuth account when the flow recorded any OAuth metadata; a bare
/// API key carries none of it.
fn is_oauth_credential(account: &StoredOAuthAccount) -> bool {
    account.account_id.is_some()
        || account.plan_type.is_some()
        || account.refresh_token.is_some()
        || account.expires_at_epoch_secs.is_some()
}

/// How a `config/value/write` or `config/batchWrite` edit combines with an existing table.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MergeStrategy {
    /// Sets the value at `keyPath`.
    Replace,
    /// Merges an object value into the table already at `keyPath`.
    Upsert,
}

/// One validated `config/value/write`-style edit.
struct ConfigEdit {
    key_path: String,
    value: Value,
    merge_strategy: MergeStrategy,
}

fn parse_merge_strategy(value: Option<&Value>) -> Result<MergeStrategy, (i64, String)> {
    match value {
        None | Some(Value::Null) => Ok(MergeStrategy::Replace),
        Some(Value::String(strategy)) if strategy == "replace" => Ok(MergeStrategy::Replace),
        Some(Value::String(strategy)) if strategy == "upsert" => Ok(MergeStrategy::Upsert),
        Some(other) => Err((
            -32602,
            format!(
                "Invalid params: unsupported `mergeStrategy` `{other}`; expected `replace` or `upsert`"
            ),
        )),
    }
}

fn json_to_toml_value(value: &Value, key_path: &str) -> Result<toml_edit::Value, (i64, String)> {
    match value {
        Value::String(text) => Ok(toml_edit::Value::from(text.clone())),
        Value::Bool(flag) => Ok(toml_edit::Value::from(*flag)),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                Ok(toml_edit::Value::from(integer))
            } else if let Some(float) = number.as_f64() {
                Ok(toml_edit::Value::from(float))
            } else {
                Err(unsupported_config_value(key_path, value))
            }
        }
        Value::Array(items) => {
            let mut array = toml_edit::Array::new();
            for item in items {
                array.push(json_to_toml_value(item, key_path)?);
            }
            Ok(toml_edit::Value::Array(array))
        }
        Value::Object(entries) => {
            let mut table = toml_edit::InlineTable::new();
            for (name, entry) in entries {
                table.insert(name, json_to_toml_value(entry, key_path)?);
            }
            Ok(toml_edit::Value::InlineTable(table))
        }
        Value::Null => Err(unsupported_config_value(key_path, value)),
    }
}

fn unsupported_config_value(key_path: &str, value: &Value) -> (i64, String) {
    (
        -32602,
        format!("invalid value for `{key_path}`: `{value}` is not a supported TOML value"),
    )
}

/// Inserts or merges `value` at the dotted `key_path` of `doc`, creating missing parent tables.
fn apply_document_edit(
    doc: &mut toml_edit::DocumentMut,
    key_path: &str,
    value: toml_edit::Value,
    merge_strategy: MergeStrategy,
) -> Result<(), (i64, String)> {
    let segments = key_path
        .split('.')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    let Some((leaf, parents)) = segments.split_last() else {
        return Err((
            -32602,
            format!("Invalid params: `keyPath` `{key_path}` is empty"),
        ));
    };
    let leaf = *leaf;
    let mut table: &mut dyn toml_edit::TableLike = doc.as_table_mut();
    for &parent in parents {
        let entry = table
            .entry(parent)
            .or_insert(toml_edit::Item::Table(toml_edit::Table::new()));
        table = entry.as_table_like_mut().ok_or_else(|| {
            (
                -32602,
                format!("invalid configuration for `{key_path}`: `{parent}` is not a table"),
            )
        })?;
    }
    if merge_strategy == MergeStrategy::Upsert
        && let toml_edit::Value::InlineTable(additions) = &value
        && let Some(existing) = table
            .get_mut(leaf)
            .and_then(toml_edit::Item::as_table_like_mut)
    {
        for (key, addition) in additions.iter() {
            existing.insert(key, toml_edit::Item::Value(addition.clone()));
        }
        return Ok(());
    }
    // Replacing the item in place keeps the key's comments and leading blank lines.
    if let Some(existing) = table.get_mut(leaf) {
        *existing = toml_edit::Item::Value(value);
    } else {
        table.insert(leaf, toml_edit::Item::Value(value));
    }
    Ok(())
}

/// Replaces `path` with `contents` through a sibling temporary file created with
/// `create_new(true)`, preserving the existing file's permissions (`0o600` for a new file).
fn write_atomic_preserving(path: &Path, contents: &str) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let file_name = path.file_name().map_or_else(
        || "tekvra.toml".to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    let mut temporary = None;
    for attempt in 0..1000_u32 {
        let candidate = parent.join(format!(".{file_name}.{}.{attempt}.tmp", std::process::id()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                if let Err(err) = file.write_all(contents.as_bytes()) {
                    drop(file);
                    let _ = fs::remove_file(&candidate);
                    return Err(err);
                }
                temporary = Some(candidate);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    let Some(temporary) = temporary else {
        return Err(std::io::Error::other(
            "could not create a temporary configuration file",
        ));
    };
    let permissions = match fs::metadata(path) {
        Ok(metadata) => Some(metadata.permissions()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            let _ = fs::remove_file(&temporary);
            return Err(err);
        }
    };
    #[cfg(unix)]
    let permissions = Some(permissions.unwrap_or_else(|| {
        use std::os::unix::fs::PermissionsExt as _;
        fs::Permissions::from_mode(0o600)
    }));
    if let Some(permissions) = permissions
        && let Err(err) = fs::set_permissions(&temporary, permissions)
    {
        let _ = fs::remove_file(&temporary);
        return Err(err);
    }
    if let Err(err) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(err);
    }
    Ok(())
}

fn parse_opt_field<T: serde::de::DeserializeOwned>(params: &Value, key: &str) -> Option<T> {
    params
        .get(key)
        .filter(|v| !v.is_null())
        .and_then(|v| serde_json::from_value(v.clone()).ok())
}

fn split_model_spec(spec: &str) -> (String, String) {
    match spec.split_once('/') {
        Some((p, m)) => (p.to_string(), m.to_string()),
        None => ("openai".to_string(), spec.to_string()),
    }
}

fn project_hash(cwd: &std::path::Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(cwd.to_string_lossy().as_bytes());
    let bytes = hasher.finalize();
    format!(
        "proj_{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3]
    )
}

fn sandbox_policy_from_mode(mode: CodexSandboxMode) -> CodexSandboxPolicy {
    match mode {
        CodexSandboxMode::ReadOnly => CodexSandboxPolicy::ReadOnly {
            network_access: false,
        },
        CodexSandboxMode::WorkspaceWrite => CodexSandboxPolicy::WorkspaceWrite {
            writable_roots: Vec::new(),
            network_access: true,
        },
        CodexSandboxMode::DangerFullAccess => CodexSandboxPolicy::DangerFullAccess,
    }
}

fn extract_prompt_text(inputs: &[CodexUserInput]) -> String {
    let mut parts = Vec::new();
    for item in inputs {
        match item {
            CodexUserInput::Text { text, .. } => parts.push(text.clone()),
            CodexUserInput::LocalImage { path } => parts.push(format!("[image: {path}]")),
        }
    }
    parts.join("\n")
}

fn summary_to_codex_thread(s: SessionSummary) -> CodexThread {
    let (provider, _) = split_model_spec(&s.model);
    CodexThread {
        id: s.id.clone(),
        session_id: s.id,
        project_id: s.project_id,
        cli_version: env!("CARGO_PKG_VERSION").to_string(),
        created_at: s.created_at,
        updated_at: s.updated_at,
        cwd: s.cwd.to_string_lossy().into_owned(),
        ephemeral: false,
        model_provider: provider,
        preview: s.preview,
        source: "appServer".to_string(),
        status: CodexThreadStatus::NotLoaded,
        turns: Vec::new(),
        forked_from_id: s.parent_id,
        name: s.title,
    }
}
