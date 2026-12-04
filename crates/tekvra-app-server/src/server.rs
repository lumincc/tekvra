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
use tekvra_config::{
    CURRENT_CONFIG_VERSION, ProvidersToml, ResolvedConfig, TekvraToml, TrustStore,
    canonicalize_or_clean, discover_skills,
};
use tekvra_core::{
    CompactionConfig, PluginToolExecutor, ReviewTarget, SessionBootstrap, SessionHandle,
    run_code_review, spawn_session,
};
use tekvra_protocol::codex_v2::{
    CodexApprovalPolicy, CodexApprovalsReviewer, CodexDynamicToolCallStatus, CodexFileUpdateChange,
    CodexItemExecutionStatus, CodexReviewTarget, CodexSandboxMode, CodexSandboxPolicy, CodexThread,
    CodexThreadItem, CodexThreadStatus, CodexTurn, CodexTurnStatus, CodexUserInput,
    CommandExecutionRequestApprovalParams, FileChangeRequestApprovalParams, InitializeParams,
    InitializeResponse, JsonRpcErrorBody, JsonRpcErrorResponse, JsonRpcId, JsonRpcNotification,
    JsonRpcRequest, JsonRpcResponse, ToolRequestUserInputParams, ToolUserInputQuestion,
    map_codex_policy,
};
use tekvra_protocol::{
    ApprovalResolution, GrantLifetime, InputDeliveryMode, PermissionMode, QueueEdit, RevertScope,
    SessionCommand, SessionEvent, ToolOutput,
};
use tekvra_providers::{
    CredentialStore, LoopbackOAuthListener, MessagePart, MessageRole, ModelRouter,
    OAuthProviderEndpoints, ProviderDriver, ProviderRegistry, SecretToken, StoredOAuthAccount,
    ToolDefinition, build_oauth_http_client, exchange_oauth_token, generate_pkce_pair,
};
use tekvra_storage::{
    FilePreImage, RolloutLog, RolloutRecord, SessionSummary, StateIndex, StorageError,
    WorkspaceSnapshotStore, snapshots::resolve_turn_id,
};
use tekvra_tools::{
    McpAuthStatus, McpGateway, MemoryStore, PtyCommandRequest, PtySessionManager, ToolsError,
};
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
    /// Sandbox requested at `thread/start`/`turn/start`; re-applied whenever the stored
    /// approval policy is pushed to the session so the policy change keeps the sandbox.
    sandbox_mode: CodexSandboxMode,
    /// Turn-level sandbox policy when one was given; takes precedence over `sandbox_mode`.
    sandbox_policy: Option<CodexSandboxPolicy>,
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
        // Config diagnostics collected while loading (withheld untrusted-project assets,
        // migrations) surface once a client is listening. The shell spawns a fresh child
        // per connection, so these fire once per backend lifetime.
        for notice in &cfg.notices {
            self.emit_notification(
                "configWarning",
                json!({
                    "summary": notice.message,
                    "details": format!("({})", notice.code),
                }),
            );
        }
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
            "thread/loaded/read" => self.rpc_thread_loaded_read(params),
            "thread/loaded/unload" => self.rpc_thread_loaded_unload(params).await,
            "thread/read" => self.rpc_thread_read(params),
            "thread/archive" => self.rpc_thread_archive(params, true),
            "thread/unarchive" => self.rpc_thread_archive(params, false),
            "thread/rollback" => self.rpc_thread_rollback(params).await,
            "thread/snapshot/list" => self.rpc_thread_snapshot_list(params),
            "thread/snapshot/read" => self.rpc_thread_snapshot_read(params),
            "thread/revert" => self.rpc_thread_revert(params).await,
            "thread/compact/start" => self.rpc_thread_compact_start(params).await,
            "thread/context/read" => self.rpc_thread_context_read(params),
            "thread/goal/set" => self.rpc_thread_goal_set(params).await,
            "thread/goal/read" => self.rpc_thread_goal_read(params),
            "thread/usage/read" => self.rpc_thread_usage_read(params),
            "thread/approvalPolicy/set" => self.rpc_thread_approval_policy_set(params).await,
            "thread/name/set" => self.rpc_thread_set_name(params),
            "turn/start" => self.rpc_turn_start(params).await,
            "turn/steer" => self.rpc_turn_steer(params).await,
            "turn/interrupt" => self.rpc_turn_interrupt(params).await,
            "turn/queue/list" => self.rpc_turn_queue_list(params),
            "turn/queue/edit" => self.rpc_turn_queue_edit(params).await,
            "review/start" => self.rpc_review_start(params).await,
            "command/exec" => self.rpc_command_exec(params).await,
            "command/exec/write" => self.rpc_command_exec_write(params).await,
            "command/exec/resize" => self.rpc_command_exec_resize(params),
            "command/exec/terminate" => self.rpc_command_exec_terminate(params),
            "model/list" => self.rpc_model_list(),
            "modelProvider/list" => self.rpc_provider_list(),
            "skills/list" => self.rpc_skills_list(),
            "skills/reload" => self.rpc_skills_reload(params).await,
            "mcpServerStatus/list" => self.rpc_mcp_status_list(),
            "mcpServer/oauth/login" => self.rpc_mcp_oauth_login(params).await,
            "config/read" => self.rpc_config_read(),
            "config/value/write" => self.rpc_config_write_single(params),
            "config/batchWrite" => self.rpc_config_write_batch(params),
            "project/trust/read" => self.rpc_project_trust_read(params),
            "project/trust/set" => self.rpc_project_trust_set(params),
            "account/read" => self.rpc_account_read(),
            "account/login/start" => self.rpc_account_login_start(params).await,
            "account/logout" => self.rpc_account_logout(params),
            "account/rateLimits/read" => self.rpc_account_rate_limits(),
            "memory/read" => self.rpc_memory_read(params),
            "memory/write" => self.rpc_memory_write(params),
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
        // A resumed session echoes its stored rollout history so the client can
        // restore the transcript before the next turn appends (a fresh thread has
        // no rollout file yet and stays empty).
        let history_turns =
            RolloutLog::read_records_readonly(&self.config_paths().state_dir, handle.session_id())
                .map(|records| history_turns_from_records(&records))
                .unwrap_or_default();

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
            turns: history_turns,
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
                    sandbox_mode: sandbox,
                    sandbox_policy: None,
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
        let requested_policy = parse_opt_field::<CodexApprovalPolicy>(&params, "approvalPolicy");
        let requested_reviewer =
            parse_opt_field::<CodexApprovalsReviewer>(&params, "approvalsReviewer");
        let approval_policy = requested_policy.clone().unwrap_or_default();
        let reviewer = requested_reviewer.unwrap_or_default();
        let mapped = map_codex_policy(Some(sandbox), None, Some(&approval_policy), Some(reviewer));

        // Already loaded: the request's policy applies in place (as `turn/start` would) and
        // the reply reports the thread's effective policy and reviewer.
        let override_requested = requested_policy.is_some() || requested_reviewer.is_some();
        let loaded = {
            let mut map = self
                .state
                .loaded
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.get_mut(&thread_id).map(|entry| {
                if let Some(ap) = &requested_policy {
                    entry.approval_policy = ap.clone();
                }
                if let Some(rv) = requested_reviewer {
                    entry.approvals_reviewer = rv;
                }
                let (provider_id, raw_model) = split_model_spec(&entry.model);
                (
                    entry.handle.clone(),
                    entry.approval_policy.clone(),
                    entry.approvals_reviewer,
                    entry.sandbox_mode,
                    entry.sandbox_policy.clone(),
                    entry.thread.clone(),
                    provider_id,
                    raw_model,
                )
            })
        };
        if let Some((
            handle,
            policy,
            effective_reviewer,
            sandbox_mode,
            sandbox_policy,
            mut thread,
            provider_id,
            raw_model,
        )) = loaded
        {
            // The loaded entry's thread snapshot predates later turns; the rollout log is
            // the same source `thread/read` uses, so a resume always restores the full
            // transcript (task 6.6).
            if let Ok(records) =
                RolloutLog::read_records_readonly(&self.config_paths().state_dir, &thread_id)
            {
                thread.turns = history_turns_from_records(&records);
            }
            if override_requested {
                self.apply_thread_policy(
                    &handle,
                    sandbox_mode,
                    sandbox_policy.as_ref(),
                    &policy,
                    effective_reviewer,
                )
                .await?;
            }
            let cwd = thread.cwd.clone();
            return Ok(json!({
                "approvalPolicy": policy,
                "approvalsReviewer": effective_reviewer,
                "cwd": cwd,
                "model": raw_model,
                "modelProvider": provider_id,
                "sandbox": sandbox_policy_from_mode(sandbox_mode),
                "thread": thread,
            }));
        }

        if let Some(w) = mapped.warning {
            self.emit_notification("configWarning", serde_json::to_value(w).unwrap_or_default());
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
                    sandbox_mode: sandbox,
                    sandbox_policy: None,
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
                    sandbox_mode: CodexSandboxMode::WorkspaceWrite,
                    sandbox_policy: None,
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

    /// `thread/loaded/read`: the live metadata of one loaded thread — the workspace root, the
    /// run status, the queued-prompt count, the model, and whether a turn is in progress — for
    /// hosts that keep several sessions loaded. An unknown or already unloaded thread is
    /// `-32602`.
    fn rpc_thread_loaded_read(&self, params: Value) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        let loaded = self
            .state
            .loaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = loaded
            .get(&thread_id)
            .ok_or_else(|| (-32602, format!("thread `{thread_id}` is not loaded")))?;
        let running = entry.handle.is_turn_running();
        let runtime = entry.handle.state_snapshot();
        Ok(json!({
            "threadId": thread_id,
            "sessionId": entry.handle.session_id(),
            "workspaceRoot": runtime.cwd,
            "status": if running { "running" } else { "idle" },
            "queuedPromptCount": entry.handle.queue().len(),
            "model": entry.model,
            "turnInProgress": running,
        }))
    }

    /// `thread/loaded/unload`: interrupts a running turn and releases the loaded session,
    /// keeping its rollout history resumable (a later `thread/resume` re-attaches it in its
    /// stored workspace). An unknown or already unloaded thread is `-32602`.
    async fn rpc_thread_loaded_unload(&self, params: Value) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        let entry = {
            let mut loaded = self
                .state
                .loaded
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loaded
                .remove(&thread_id)
                .ok_or_else(|| (-32602, format!("thread `{thread_id}` is not loaded")))?
        };
        // Interrupt first so a running turn stops before the session actor releases; the
        // command is a no-op on an idle session.
        let _ = entry.handle.send(SessionCommand::InterruptTurn).await;
        // Shut the session down so the actor stops and releases its rollout writer lease;
        // host tasks could otherwise hold handle clones that keep the session alive.
        let _ = entry.handle.shutdown().await;
        // Dropping the entry drops the loaded map's own handle; the rollout log and the state
        // index stay on disk for `thread/resume`.
        drop(entry);
        Ok(json!({ "threadId": thread_id, "unloaded": true }))
    }

    fn rpc_thread_read(&self, params: Value) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        let loaded_thread = self
            .state
            .loaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&thread_id)
            .map(|entry| entry.thread.clone());
        let mut thread = match loaded_thread {
            Some(thread) => thread,
            None => {
                let summary = self
                    .state
                    .state_index
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get_session(&thread_id)
                    .map_err(|e| (-32603, e.to_string()))?
                    .ok_or_else(|| (-32602, format!("unknown thread `{thread_id}`")))?;
                summary_to_codex_thread(summary)
            }
        };
        // Loaded or not, the rollout log is the transcript's source of truth (task 6.6).
        thread.turns =
            RolloutLog::read_records_readonly(&self.config_paths().state_dir, &thread_id)
                .map(|records| history_turns_from_records(&records))
                .unwrap_or_default();
        Ok(json!({ "thread": thread }))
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

    /// `thread/snapshot/list`: the loaded thread's pre-mutation snapshot manifests, newest first.
    ///
    /// The manifests are the changes view's source of truth (design D3): each one carries the
    /// owning turn id, its monotonic sequence, and per-path pre-image summaries describing the
    /// state captured before that turn's mutations.
    fn rpc_thread_snapshot_list(&self, params: Value) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        let handle = self.lookup_handle(&thread_id)?;
        let mut manifests = self
            .state
            .snapshots
            .list_manifests(handle.session_id())
            .map_err(storage_error_rpc)?;
        manifests.reverse();
        let data: Vec<Value> = manifests.iter().map(snapshot_manifest_wire).collect();
        Ok(json!({ "data": data }))
    }

    /// `thread/snapshot/read`: the unified diff of one manifest path against its current
    /// workspace content, with added/removed line counts.
    ///
    /// The diff is computed server side from the snapshot store's content-addressed blob and the
    /// current file, so a deleted file renders as removed content and a file the turn created
    /// renders as added content. A path outside the manifest's workspace root, or one the manifest
    /// never captured, is refused with `-32602`.
    fn rpc_thread_snapshot_read(&self, params: Value) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        let snapshot_id = req_str(&params, "snapshotId")?;
        let rel = req_str(&params, "path")?;
        let handle = self.lookup_handle(&thread_id)?;
        let manifests = self
            .state
            .snapshots
            .list_manifests(handle.session_id())
            .map_err(storage_error_rpc)?;
        let manifest = manifests
            .iter()
            .find(|m| m.snapshot_id == snapshot_id)
            .ok_or_else(|| {
                (
                    -32602,
                    format!("snapshot `{snapshot_id}` is unknown for thread `{thread_id}`"),
                )
            })?;
        let entry = manifest.entries.get(&rel).ok_or_else(|| {
            (
                -32602,
                format!("path `{rel}` is absent from snapshot `{snapshot_id}`"),
            )
        })?;
        let (abs, workspace_rel) = resolve_snapshot_path(&manifest.workspace_root, &rel)?;

        let (pre_image_bytes, existed_before) = match entry {
            FilePreImage::Existed { sha256, .. } => (
                Some(self.state.snapshots.read_blob(sha256).map_err(|e| {
                    (
                        -32603,
                        format!("failed to read pre-image blob `{sha256}`: {e}"),
                    )
                })?),
                true,
            ),
            FilePreImage::Absent => (None, false),
        };
        let pre_image_text = pre_image_bytes
            .as_deref()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .unwrap_or_default();
        let (current_text, current_exists) = match fs::read(&abs) {
            Ok(bytes) => (String::from_utf8_lossy(&bytes).into_owned(), true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => (String::new(), false),
            Err(err) => {
                return Err((-32603, format!("failed to read `{}`: {err}", abs.display())));
            }
        };

        let (unified_diff, additions, deletions) =
            tekvra_tools::build_unified_diff(&workspace_rel, None, &pre_image_text, &current_text);
        let mut result = json!({
            "threadId": thread_id,
            "snapshotId": manifest.snapshot_id,
            "turnId": manifest.turn_id,
            "seq": manifest.seq,
            "path": rel,
            "existsInWorkspace": current_exists,
            "existedBeforeTurn": existed_before,
            "unifiedDiff": unified_diff,
            "additions": additions,
            "deletions": deletions,
        });
        if let FilePreImage::Existed { sha256, mode } = entry {
            result["sha256"] = json!(sha256);
            result["mode"] = json!(mode);
        }
        Ok(result)
    }

    /// `thread/revert`: rewinds the loaded thread to `turnId`, reporting the executed outcome.
    ///
    /// The selector is resolved against the session's rollout records exactly as the interactive
    /// revert does (a 1-based turn index or an exact turn id), an unmatched selector is `-32602`,
    /// and a storage failure during the revert is `-32603`. The thread stays loaded at its new
    /// boundary, so a later `thread/snapshot/list` shows the same manifests.
    async fn rpc_thread_revert(&self, params: Value) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        let selector = req_str(&params, "turnId")?;
        let scope = match params.get("scope").and_then(Value::as_str) {
            None | Some("conversationAndFiles") => RevertScope::ConversationAndFiles,
            Some("conversation") => RevertScope::ConversationOnly,
            Some(other) => {
                return Err((
                    -32602,
                    format!(
                        "Invalid params: `scope` must be `conversation` or `conversationAndFiles`, got `{other}`"
                    ),
                ));
            }
        };
        let handle = self.lookup_handle(&thread_id)?;
        let records =
            RolloutLog::read_records_readonly(&self.config_paths().state_dir, handle.session_id())
                .map_err(|e| (-32603, e.to_string()))?;
        let turn_id = resolve_turn_id(&records, &selector).map_err(storage_error_rpc)?;
        let outcome = handle
            .revert(&turn_id, scope)
            .await
            .map_err(|e| (-32603, e.to_string()))?;
        Ok(json!({
            "threadId": thread_id,
            "turnId": turn_id,
            "scope": scope_wire_name(scope),
            "restoredPaths": outcome.restored_paths,
            "remainingRecords": outcome.remaining_records,
            "preservedBranchSessionId": outcome.preserved_branch_session_id,
        }))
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

    /// `thread/context/read`: the three inputs of the TUI's `/context` overlay — the active
    /// model's context window from the provider catalog (`null` for an unknown provider), the
    /// latest frame snapshot (`messageCount` is `0` until the first turn), and the compaction
    /// override the session was spawned with.
    fn rpc_thread_context_read(&self, params: Value) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        let handle = self.lookup_handle(&thread_id)?;
        let snap = handle.state_snapshot();
        let context_window_tokens = self
            .state
            .router
            .route_spec(&snap.active_model)
            .ok()
            .map(|(_, caps)| caps.context_window);
        let frame = snap.last_frame_snapshot.map(|f| {
            json!({
                "generation": f.generation,
                "developerPrefixBytes": f.developer_prefix_bytes,
                "toolsBytes": f.tools_bytes,
                "messageCount": f.message_count,
            })
        });
        Ok(json!({
            "contextWindowTokens": context_window_tokens,
            "frame": frame,
            "compactionMaxTokens": loaded_compaction_config().max_estimated_tokens_override,
        }))
    }

    /// `thread/goal/set`: forwards `SetGoal` to the session; the runner applies it
    /// asynchronously, so the reply echoes the requested condition and `thread/goal/read`
    /// reports the applied value.
    async fn rpc_thread_goal_set(&self, params: Value) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        let condition = match params.get("condition") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            }
            Some(_) => return Err((-32602, "`condition` must be a string or null".to_string())),
        };
        let handle = self.lookup_handle(&thread_id)?;
        handle
            .send(SessionCommand::SetGoal {
                condition: condition.clone(),
            })
            .await
            .map_err(|e| (-32603, e.to_string()))?;
        Ok(json!({ "goal": condition }))
    }

    /// `thread/goal/read`: the live goal from the session's runtime state.
    fn rpc_thread_goal_read(&self, params: Value) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        let handle = self.lookup_handle(&thread_id)?;
        Ok(json!({ "goal": handle.state_snapshot().goal }))
    }

    /// `thread/usage/read`: the loaded session's cumulative token and cost usage next to the
    /// active model's context window — the same figures `thread/tokenUsage/updated` totals.
    fn rpc_thread_usage_read(&self, params: Value) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        let handle = self.lookup_handle(&thread_id)?;
        let snap = handle.state_snapshot();
        let usage = snap.cumulative_usage;
        Ok(json!({
            "usage": {
                "inputTokens": usage.input_tokens,
                "cachedInputTokens": usage.cached_input_tokens,
                "outputTokens": usage.output_tokens,
                "reasoningOutputTokens": usage.reasoning_tokens,
                "totalTokens": usage.input_tokens + usage.output_tokens,
                "costUsd": usage.cost_usd,
            },
            "contextWindowTokens": snap.context_window,
        }))
    }

    /// `thread/approvalPolicy/set`: stores `approvalPolicy` on the loaded thread so later
    /// `turn/start`s without their own policy keep it, and pushes the mapped permission mode
    /// to the session right away under the thread's remembered sandbox and reviewer.
    async fn rpc_thread_approval_policy_set(&self, params: Value) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        let policy: CodexApprovalPolicy =
            serde_json::from_value(params.get("approvalPolicy").cloned().ok_or_else(|| {
                (
                    -32602,
                    "Invalid params: missing `approvalPolicy`".to_string(),
                )
            })?)
            .map_err(|err| (-32602, format!("invalid `approvalPolicy`: {err}")))?;
        let (handle, reviewer, sandbox_mode, sandbox_policy) = {
            let mut map = self
                .state
                .loaded
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = map
                .get_mut(&thread_id)
                .ok_or_else(|| (-32602, format!("thread `{thread_id}` is not loaded")))?;
            entry.approval_policy = policy.clone();
            (
                entry.handle.clone(),
                entry.approvals_reviewer,
                entry.sandbox_mode,
                entry.sandbox_policy.clone(),
            )
        };
        self.apply_thread_policy(
            &handle,
            sandbox_mode,
            sandbox_policy.as_ref(),
            &policy,
            reviewer,
        )
        .await?;
        Ok(json!({ "approvalPolicy": policy }))
    }

    /// Maps a thread's sandbox, approval policy, and reviewer onto a permission mode and
    /// pushes it to the session, forwarding the mapper's `configWarning` when present.
    async fn apply_thread_policy(
        &self,
        handle: &SessionHandle,
        sandbox_mode: CodexSandboxMode,
        sandbox_policy: Option<&CodexSandboxPolicy>,
        policy: &CodexApprovalPolicy,
        reviewer: CodexApprovalsReviewer,
    ) -> Result<(), (i64, String)> {
        let mapped = map_codex_policy(
            Some(sandbox_mode),
            sandbox_policy,
            Some(policy),
            Some(reviewer),
        );
        handle
            .send(SessionCommand::SetMode { mode: mapped.mode })
            .await
            .map_err(|e| (-32603, e.to_string()))?;
        if let Some(w) = mapped.warning {
            self.emit_notification("configWarning", serde_json::to_value(w).unwrap_or_default());
        }
        Ok(())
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

    /// Opens the project memory store for a `memory/*` request: `cwd` defaults to the
    /// server's configured workspace exactly as `thread/start` does.
    fn memory_store(&self, params: &Value) -> Result<MemoryStore, (i64, String)> {
        let cfg = self
            .state
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cwd = params
            .get("cwd")
            .and_then(Value::as_str)
            .map_or_else(|| cfg.cwd.clone(), PathBuf::from);
        Ok(MemoryStore::open(&cfg.paths.state_dir, &cwd))
    }

    /// `memory/read`: path and full content of the project `MEMORY.md` the `tekvra memory`
    /// command uses (empty content when the file does not exist yet).
    fn rpc_memory_read(&self, params: Value) -> Result<Value, (i64, String)> {
        let store = self.memory_store(&params)?;
        Ok(json!({ "path": store.path(), "content": store.load() }))
    }

    /// `memory/write`: replaces the memory file under the same size cap as `append`; a cap
    /// violation (`-32602`) or I/O failure (`-32603`) leaves the existing file unchanged.
    fn rpc_memory_write(&self, params: Value) -> Result<Value, (i64, String)> {
        let content: String = params
            .get("content")
            .cloned()
            .ok_or_else(|| (-32602, "missing `content`".to_string()))
            .and_then(|v| {
                serde_json::from_value(v)
                    .map_err(|_| (-32602, "`content` must be a string".to_string()))
            })?;
        let store = self.memory_store(&params)?;
        let bytes = store.write(&content).map_err(|e| match e {
            ToolsError::InvalidInput { .. } => (-32602, e.to_string()),
            _ => (-32603, e.to_string()),
        })?;
        Ok(json!({ "path": store.path(), "bytes": bytes }))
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

        // Overrides become the thread's remembered policy; a turn without them keeps whatever
        // `thread/approvalPolicy/set` or an earlier turn stored.
        let override_requested =
            sandbox_policy.is_some() || approval_policy.is_some() || reviewer.is_some();
        let (handle, policy, effective_reviewer, sandbox_mode, sandbox_policy) = {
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
            if let Some(sp) = &sandbox_policy {
                entry.sandbox_policy = Some(sp.clone());
            }
            (
                entry.handle.clone(),
                entry.approval_policy.clone(),
                entry.approvals_reviewer,
                entry.sandbox_mode,
                entry.sandbox_policy.clone(),
            )
        };

        if override_requested {
            self.apply_thread_policy(
                &handle,
                sandbox_mode,
                sandbox_policy.as_ref(),
                &policy,
                effective_reviewer,
            )
            .await?;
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

        Ok(json!({ "turn": turn_stub, "approvalPolicy": policy }))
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

    /// `turn/queue/list`: the loaded thread's live message queue in order.
    fn rpc_turn_queue_list(&self, params: Value) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        let handle = self.lookup_handle(&thread_id)?;
        Ok(json!({ "data": handle.queue() }))
    }

    /// `turn/queue/edit`: applies one [`QueueEdit`]. The target id is checked against the
    /// live queue first so an unknown prompt answers `-32602`; the session would otherwise
    /// only report it asynchronously as a `configWarning`.
    async fn rpc_turn_queue_edit(&self, params: Value) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        let edit_value = params
            .get("edit")
            .cloned()
            .ok_or_else(|| (-32602, "missing `edit`".to_string()))?;
        let edit: QueueEdit = serde_json::from_value(edit_value)
            .map_err(|e| (-32602, format!("invalid `edit`: {e}")))?;
        let handle = self.lookup_handle(&thread_id)?;
        if let Some(id) = queue_edit_target(&edit) {
            let known = handle.queue().iter().any(|q| q.id == id);
            if !known {
                return Err((-32602, format!("queue prompt `{id}` is not queued")));
            }
        }
        handle
            .send(SessionCommand::EditQueue { edit })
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

    /// `skills/reload`: forwards `RefreshSkills` to the loaded thread (core rediscovers into
    /// its runner config and injects the roster into the next turn) and rediscovers into the
    /// server's config copy, which `skills/list` reads.
    async fn rpc_skills_reload(&self, params: Value) -> Result<Value, (i64, String)> {
        let thread_id = req_str(&params, "threadId")?;
        let handle = self.lookup_handle(&thread_id)?;
        handle
            .send(SessionCommand::RefreshSkills)
            .await
            .map_err(|e| (-32603, e.to_string()))?;
        self.rediscover_skills();
        Ok(json!({}))
    }

    /// Replaces `config.skills` with a fresh `discover_skills` run over the same inputs core's
    /// `RefreshSkills` uses (global dir, home, project root, folder trust). An unreadable trust
    /// store keeps the current roster, as core does.
    fn rediscover_skills(&self) {
        let mut cfg = self
            .state
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Ok(trust) = TrustStore::load(&cfg.paths.state_dir) else {
            return;
        };
        cfg.skills = discover_skills(
            &cfg.paths.global_config_dir,
            cfg.paths.home_dir.as_deref(),
            &cfg.project_root,
            trust.is_trusted(&cfg.project_root),
        )
        .skills;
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
        let file = parse_config_file(params.get("file"))?;
        self.apply_config_edits(&[ConfigEdit {
            key_path,
            value,
            merge_strategy,
            file,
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
            let file = parse_config_file(item.get("file"))?;
            edits.push(ConfigEdit {
                key_path,
                value,
                merge_strategy,
                file,
            });
        }
        self.apply_config_edits(&edits)
    }

    /// Applies `edits` to `tekvra.toml` and/or `providers.toml` in the global configuration
    /// directory. Every document is read, edited, and validated before the first write, so a
    /// bad edit in a batch touching both files leaves both untouched.
    fn apply_config_edits(&self, edits: &[ConfigEdit]) -> Result<Value, (i64, String)> {
        let mut cfg = self
            .state
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tekvra_path = cfg.paths.global_config_dir.join("tekvra.toml");
        let providers_path = cfg.paths.global_config_dir.join("providers.toml");
        if edits.is_empty() {
            return Ok(config_write_response(&[], &tekvra_path));
        }

        let mut writes: Vec<(PathBuf, String)> = Vec::new();
        let mut live_model: Option<String> = None;
        for (file, path) in [
            (ConfigFile::Tekvra, &tekvra_path),
            (ConfigFile::Providers, &providers_path),
        ] {
            let file_edits = edits
                .iter()
                .filter(|edit| edit.file == file)
                .collect::<Vec<_>>();
            if file_edits.is_empty() {
                continue;
            }
            let mut doc = read_config_document(path)?;
            for edit in &file_edits {
                let value = json_to_toml_value(&edit.value, &edit.key_path)?;
                apply_document_edit(&mut doc, &edit.key_path, value, edit.merge_strategy)?;
            }
            let serialized = doc.to_string();
            let key_list = file_edits
                .iter()
                .map(|edit| edit.key_path.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            match file {
                ConfigFile::Tekvra => {
                    let validated = toml::from_str::<TekvraToml>(&serialized).map_err(|err| {
                        (
                            -32602,
                            format!("invalid configuration for `{key_list}`: {err}"),
                        )
                    })?;
                    if file_edits.iter().any(|edit| edit.key_path == "model") {
                        live_model = Some(validated.model);
                    }
                }
                ConfigFile::Providers => {
                    toml::from_str::<ProvidersToml>(&serialized).map_err(|err| {
                        (
                            -32602,
                            format!(
                                "invalid configuration for `{key_list}` in `{}`: {err}",
                                path.display()
                            ),
                        )
                    })?;
                }
            }
            writes.push((path.clone(), serialized));
        }

        for (path, contents) in &writes {
            write_atomic_preserving(path, contents)
                .map_err(|err| (-32603, format!("failed I/O on `{}`: {err}", path.display())))?;
        }
        // Only the default model is read live by this process; provider accounts are read by
        // the driver at startup, so `providers.toml` edits apply after a backend restart.
        if let Some(model) = live_model {
            cfg.settings.model = model;
        }
        Ok(config_write_response(&writes, &tekvra_path))
    }

    /// `project/trust/read`: whether `cwd` (or an ancestor) is in the trust store the
    /// configuration loader consults, so a client can prompt before the backend starts there.
    fn rpc_project_trust_read(&self, params: Value) -> Result<Value, (i64, String)> {
        let cwd = PathBuf::from(req_str(&params, "cwd")?);
        let state_dir = self
            .state
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .paths
            .state_dir
            .clone();
        let store = TrustStore::load(&state_dir)
            .map_err(|err| (-32603, format!("failed to load the trust store: {err}")))?;
        Ok(trust_status(&store, &cwd))
    }

    /// `project/trust/set`: grants or revokes trust for the canonical `cwd`, persisting the
    /// decision for the next configuration load (a backend started in that directory).
    fn rpc_project_trust_set(&self, params: Value) -> Result<Value, (i64, String)> {
        let cwd = PathBuf::from(req_str(&params, "cwd")?);
        let Some(trusted) = params.get("trusted").and_then(Value::as_bool) else {
            return Err((
                -32602,
                "Invalid params: `trusted` must be a boolean".to_string(),
            ));
        };
        let state_dir = self
            .state
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .paths
            .state_dir
            .clone();
        let mut store = TrustStore::load(&state_dir)
            .map_err(|err| (-32603, format!("failed to load the trust store: {err}")))?;
        let canonical = canonicalize_or_clean(&cwd);
        let persisted = if trusted {
            store.grant_trust(&canonical).map(|_| ())
        } else {
            store.revoke_trust(&canonical).map(|_| ())
        };
        persisted.map_err(|err| (-32603, format!("failed to persist the trust store: {err}")))?;
        Ok(trust_status(&store, &cwd))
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

    /// The state directory the loaded configuration points at (rollouts, state index).
    fn config_paths(&self) -> tekvra_config::ConfigPaths {
        self.state
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .paths
            .clone()
    }

    async fn spawn_loaded_session(
        &self,
        session_id: Option<String>,
        parent_session_id: Option<String>,
        workspace_root: PathBuf,
        initial_mode: PermissionMode,
        model_override: Option<String>,
    ) -> Result<SessionHandle, (i64, String)> {
        let cfg = self
            .state
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        // The request's mode and model travel as per-session overrides, so `spawn_session`
        // applies them after the workspace's own project configuration resolves.
        let state_dir = cfg.paths.state_dir.clone();
        spawn_session(SessionBootstrap {
            session_id,
            parent_session_id,
            workspace_root,
            state_dir,
            config: cfg,
            initial_mode: Some(initial_mode),
            model_override,
            router: self.state.router.clone(),
            driver: Arc::clone(&self.state.driver),
            state_index: Some(Arc::clone(&self.state.state_index)),
            compaction: loaded_compaction_config(),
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
                    SessionEvent::QueueUpdated {
                        thread_id,
                        items,
                        change,
                    } => {
                        emit_notif_raw(
                            &out_tx,
                            "turn/queue/updated",
                            json!({
                                "threadId": thread_id,
                                "items": items,
                                "change": change,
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

/// Compaction settings every loaded session runs with; `thread/context/read` reports the
/// same override so the two never drift.
fn loaded_compaction_config() -> CompactionConfig {
    CompactionConfig::default()
}

/// Prompt id a [`QueueEdit`] targets; `None` for `release_held`, which has no single target.
fn queue_edit_target(edit: &QueueEdit) -> Option<&str> {
    match edit {
        QueueEdit::Edit { id, .. }
        | QueueEdit::Move { id, .. }
        | QueueEdit::Remove { id }
        | QueueEdit::SetHeld { id, .. }
        | QueueEdit::SendNow { id } => Some(id),
        QueueEdit::ReleaseHeld => None,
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

/// Builds the `item/completed` thread item for a finished core item.
///
/// `ToolOutput::TodoList` becomes a Codex-native `dynamicToolCall` (`tool: "todo_write"`, the
/// whole list under `arguments.todos`) instead of a plain `agentMessage`. `item/started` for the
/// same item stays the generic `commandExecution` stub from [`stub_thread_item`] because core's
/// start event reports only `tool_call`, so the item type flips at completion the way
/// `fileChange` already does.
fn completed_thread_item(
    item_id: &str,
    text: &str,
    tool_output: Option<&ToolOutput>,
) -> CodexThreadItem {
    match tool_output {
        Some(ToolOutput::TodoList { todos }) => CodexThreadItem::DynamicToolCall {
            id: item_id.to_string(),
            tool: "todo_write".to_string(),
            arguments: json!({ "todos": todos }),
            status: CodexDynamicToolCallStatus::Completed,
            success: Some(true),
        },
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

/// Rebuilds `CodexThread.turns` from a session's rollout records so `thread/resume` and
/// `thread/read` hand back the restored history (messages, tool cards, and turn status)
/// the session actor itself replayed into its frame. Records outside a turn are skipped.
fn history_turns_from_records(records: &[RolloutRecord]) -> Vec<CodexTurn> {
    let mut turns: Vec<CodexTurn> = Vec::new();
    let mut item_seq = 0usize;
    for record in records {
        match record {
            RolloutRecord::TurnStarted { turn_id, .. } => turns.push(CodexTurn {
                id: turn_id.clone(),
                items: Vec::new(),
                status: CodexTurnStatus::InProgress,
                error: None,
            }),
            RolloutRecord::Message { turn_id, message } => {
                let Some(turn) = turns.iter_mut().find(|t| &t.id == turn_id) else {
                    continue;
                };
                for part in &message.parts {
                    let item = match (message.role, part) {
                        (MessageRole::User, MessagePart::Text { text, .. }) => {
                            item_seq += 1;
                            CodexThreadItem::UserMessage {
                                id: format!("hist_u{item_seq}"),
                                content: vec![tekvra_protocol::codex_v2::CodexUserInput::Text {
                                    text: text.clone(),
                                    text_elements: Vec::new(),
                                }],
                            }
                        }
                        (MessageRole::Assistant, MessagePart::Text { text, .. }) => {
                            item_seq += 1;
                            CodexThreadItem::AgentMessage {
                                id: format!("hist_a{item_seq}"),
                                text: text.clone(),
                            }
                        }
                        _ => continue,
                    };
                    turn.items.push(item);
                }
            }
            RolloutRecord::ToolCard {
                turn_id,
                call_id,
                output,
                ..
            } => {
                let Some(turn) = turns.iter_mut().find(|t| &t.id == turn_id) else {
                    continue;
                };
                let text = match output {
                    ToolOutput::Terminal {
                        filtered_output, ..
                    } => filtered_output.clone(),
                    _ => String::new(),
                };
                turn.items
                    .push(completed_thread_item(call_id, &text, Some(output)));
            }
            RolloutRecord::TurnCompleted {
                turn_id, status, ..
            } => {
                if let Some(turn) = turns.iter_mut().find(|t| &t.id == turn_id) {
                    turn.status = match status.as_str() {
                        "completed" => CodexTurnStatus::Completed,
                        "failed" => CodexTurnStatus::Failed,
                        "interrupted" => CodexTurnStatus::Interrupted,
                        _ => CodexTurnStatus::Completed,
                    };
                }
            }
            _ => {}
        }
    }
    turns
}

fn req_str(params: &Value, key: &str) -> Result<String, (i64, String)> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| (-32602, format!("missing string parameter `{key}`")))
}

/// Renders one `SnapshotManifest` for `thread/snapshot/list`: newest-first manifests whose
/// `files` array summarizes each captured pre-image.
fn snapshot_manifest_wire(manifest: &tekvra_storage::SnapshotManifest) -> Value {
    let files: Vec<Value> = manifest
        .entries
        .iter()
        .map(|(path, entry)| match entry {
            FilePreImage::Absent => json!({ "path": path, "existed": false }),
            FilePreImage::Existed { sha256, mode } => {
                json!({ "path": path, "existed": true, "sha256": sha256, "mode": mode })
            }
        })
        .collect();
    json!({
        "snapshotId": manifest.snapshot_id,
        "sessionId": manifest.session_id,
        "turnId": manifest.turn_id,
        "seq": manifest.seq,
        "workspaceRoot": manifest.workspace_root,
        "files": files,
    })
}

/// Resolves a manifest's workspace-relative `rel` path inside the manifest's workspace root,
/// refusing anything that escapes it lexically or through a symlink (`-32602`).
fn resolve_snapshot_path(
    workspace_root: &Path,
    rel: &str,
) -> Result<(PathBuf, PathBuf), (i64, String)> {
    let candidate = Path::new(rel);
    let violation = |message: String| (-32602_i64, message);
    if candidate.is_absolute()
        || candidate
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(violation(format!(
            "path `{rel}` is not a workspace-relative path inside `{}`",
            workspace_root.display()
        )));
    }
    let canonical_ws = fs::canonicalize(workspace_root).map_err(|e| {
        (
            -32603,
            format!(
                "failed to resolve workspace root `{}`: {e}",
                workspace_root.display()
            ),
        )
    })?;
    tekvra_tools::resolve_inside_workspace(&canonical_ws, candidate).map_err(|err| match err {
        ToolsError::PathViolation { message, .. } => violation(message),
        other => (-32603, other.to_string()),
    })
}

/// Wire name of a revert scope in `thread/revert` responses.
fn scope_wire_name(scope: RevertScope) -> &'static str {
    match scope {
        RevertScope::ConversationOnly => "conversation",
        RevertScope::FilesOnly => "files",
        RevertScope::ConversationAndFiles => "conversationAndFiles",
    }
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

/// `project/trust/*` result: the store's verdict for `cwd` with its canonical path.
fn trust_status(store: &TrustStore, cwd: &Path) -> Value {
    let trusted = store.is_trusted(cwd);
    json!({
        "trusted": trusted,
        "status": if trusted { "trusted" } else { "untrusted" },
        "cwd": canonicalize_or_clean(cwd).to_string_lossy(),
    })
}

/// Configuration document a `config/value/write`-style edit targets.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ConfigFile {
    /// `tekvra.toml` (the default when `file` is absent).
    Tekvra,
    /// `providers.toml`.
    Providers,
}

fn parse_config_file(value: Option<&Value>) -> Result<ConfigFile, (i64, String)> {
    match value {
        None | Some(Value::Null) => Ok(ConfigFile::Tekvra),
        Some(Value::String(name)) if name == "tekvra" => Ok(ConfigFile::Tekvra),
        Some(Value::String(name)) if name == "providers" => Ok(ConfigFile::Providers),
        Some(other) => Err((
            -32602,
            format!(
                "Invalid params: unsupported `file` `{other}`; expected `tekvra` or `providers`"
            ),
        )),
    }
}

/// One validated `config/value/write`-style edit.
struct ConfigEdit {
    key_path: String,
    value: Value,
    merge_strategy: MergeStrategy,
    file: ConfigFile,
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

/// Reads `path` as a TOML document, starting a missing file from the current schema version.
fn read_config_document(path: &Path) -> Result<toml_edit::DocumentMut, (i64, String)> {
    let existing = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            format!("version = {CURRENT_CONFIG_VERSION}\n")
        }
        Err(err) => {
            return Err((-32603, format!("failed I/O on `{}`: {err}", path.display())));
        }
    };
    existing.parse::<toml_edit::DocumentMut>().map_err(|err| {
        (
            -32603,
            format!("invalid TOML in `{}`: {err}", path.display()),
        )
    })
}

/// Builds the `config/value/write` reply: `filePath` names the first file written (or
/// `default_path` for an empty batch) and `files` lists every written file once a batch
/// touched both documents.
fn config_write_response(writes: &[(PathBuf, String)], default_path: &Path) -> Value {
    let first = writes
        .first()
        .map_or(default_path, |(path, _)| path.as_path());
    let mut response = json!({
        "filePath": first.to_string_lossy(),
        "status": "ok",
        "version": CURRENT_CONFIG_VERSION.to_string(),
    });
    if writes.len() > 1 {
        response["files"] = Value::Array(
            writes
                .iter()
                .map(|(path, _)| Value::String(path.to_string_lossy().into_owned()))
                .collect(),
        );
    }
    response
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

/// One segment of a dotted `keyPath`: a table key or a `[n]` array index.
#[derive(Debug, Clone, PartialEq, Eq)]
enum KeySegment {
    Name(String),
    Index(usize),
}

fn invalid_key_path(key_path: &str, reason: &str) -> (i64, String) {
    (
        -32602,
        format!("Invalid params: `keyPath` `{key_path}` {reason}"),
    )
}

/// Splits a `keyPath` such as `providers.openai.accounts[0].api_key` into table keys and
/// array indices. Empty dotted segments are skipped, as a plain `split('.')` would.
fn parse_key_path(key_path: &str) -> Result<Vec<KeySegment>, (i64, String)> {
    let mut segments = Vec::new();
    for part in key_path.split('.') {
        let (name, mut rest) = match part.find('[') {
            Some(open) => (&part[..open], &part[open..]),
            None => (part, ""),
        };
        if !name.is_empty() {
            segments.push(KeySegment::Name(name.to_string()));
        }
        while !rest.is_empty() {
            let Some(close) = rest.find(']') else {
                return Err(invalid_key_path(key_path, "has an unterminated `[`"));
            };
            let index = rest[1..close]
                .parse::<usize>()
                .map_err(|_| invalid_key_path(key_path, "has a non-numeric array index"))?;
            segments.push(KeySegment::Index(index));
            rest = &rest[close + 1..];
            if !rest.is_empty() && !rest.starts_with('[') {
                return Err(invalid_key_path(key_path, "has text after `]`"));
            }
        }
    }
    if segments.is_empty() {
        return Err(invalid_key_path(key_path, "is empty"));
    }
    if matches!(segments.first(), Some(KeySegment::Index(_))) {
        return Err(invalid_key_path(
            key_path,
            "starts with an array index; the document root is a table",
        ));
    }
    Ok(segments)
}

/// Inserts or merges `value` at the dotted `key_path` of `doc`, creating missing parent
/// tables and array-of-tables entries (`accounts[0].api_key` creates the first account when
/// the array is absent; an index past the end is refused).
fn apply_document_edit(
    doc: &mut toml_edit::DocumentMut,
    key_path: &str,
    value: toml_edit::Value,
    merge_strategy: MergeStrategy,
) -> Result<(), (i64, String)> {
    let segments = parse_key_path(key_path)?;
    apply_in_table(
        doc.as_table_mut(),
        &segments,
        key_path,
        value,
        merge_strategy,
    )
}

fn not_a_container(key_path: &str, name: &str, kind: &str) -> (i64, String) {
    (
        -32602,
        format!("invalid configuration for `{key_path}`: `{name}` is not {kind}"),
    )
}

fn index_out_of_range(key_path: &str, index: usize, len: usize) -> (i64, String) {
    (
        -32602,
        format!(
            "invalid configuration for `{key_path}`: index `{index}` is out of range; the array holds {len} element(s)"
        ),
    )
}

fn apply_in_table(
    table: &mut dyn toml_edit::TableLike,
    segments: &[KeySegment],
    key_path: &str,
    value: toml_edit::Value,
    merge_strategy: MergeStrategy,
) -> Result<(), (i64, String)> {
    let Some((first, rest)) = segments.split_first() else {
        return Err(invalid_key_path(key_path, "is empty"));
    };
    let KeySegment::Name(name) = first else {
        return Err(invalid_key_path(
            key_path,
            "places an array index where a table key is required",
        ));
    };
    if rest.is_empty() {
        return set_in_table(table, name, value, merge_strategy);
    }
    match rest.first() {
        Some(KeySegment::Index(index)) => {
            // An index follows: the entry must be, or become, an array of tables.
            let entry = table
                .entry(name)
                .or_insert_with(|| toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new()));
            let index = *index;
            match entry {
                toml_edit::Item::ArrayOfTables(array) => apply_in_array_of_tables(
                    array,
                    index,
                    &rest[1..],
                    key_path,
                    value,
                    merge_strategy,
                ),
                toml_edit::Item::Value(toml_edit::Value::Array(array)) => {
                    apply_in_array(array, index, &rest[1..], key_path, value, merge_strategy)
                }
                _ => Err(not_a_container(key_path, name, "an array")),
            }
        }
        Some(KeySegment::Name(_)) => {
            let entry = table
                .entry(name)
                .or_insert(toml_edit::Item::Table(toml_edit::Table::new()));
            match entry {
                toml_edit::Item::Table(inner) => {
                    apply_in_table(inner, rest, key_path, value, merge_strategy)
                }
                toml_edit::Item::Value(toml_edit::Value::InlineTable(inner)) => {
                    apply_in_table(inner, rest, key_path, value, merge_strategy)
                }
                _ => Err(not_a_container(key_path, name, "a table")),
            }
        }
        None => unreachable!("rest is non-empty"),
    }
}

/// Sets or merges the leaf `value` at `name`, keeping an existing key's comments when replacing.
fn set_in_table(
    table: &mut dyn toml_edit::TableLike,
    name: &str,
    value: toml_edit::Value,
    merge_strategy: MergeStrategy,
) -> Result<(), (i64, String)> {
    if merge_strategy == MergeStrategy::Upsert
        && let toml_edit::Value::InlineTable(additions) = &value
        && let Some(existing) = table
            .get_mut(name)
            .and_then(toml_edit::Item::as_table_like_mut)
    {
        for (key, addition) in additions.iter() {
            existing.insert(key, toml_edit::Item::Value(addition.clone()));
        }
        return Ok(());
    }
    // Replacing the item in place keeps the key's comments and leading blank lines.
    if let Some(existing) = table.get_mut(name) {
        *existing = toml_edit::Item::Value(value);
    } else {
        table.insert(name, toml_edit::Item::Value(value));
    }
    Ok(())
}

fn apply_in_array_of_tables(
    array: &mut toml_edit::ArrayOfTables,
    index: usize,
    rest: &[KeySegment],
    key_path: &str,
    value: toml_edit::Value,
    merge_strategy: MergeStrategy,
) -> Result<(), (i64, String)> {
    if rest.is_empty() {
        // The leaf is the whole element: append, replace, or merge into the table at `index`.
        if index == array.len() {
            array.push(table_from_value(value, key_path)?);
            return Ok(());
        }
        let Some(element) = array.get_mut(index) else {
            return Err(index_out_of_range(key_path, index, array.len()));
        };
        if merge_strategy == MergeStrategy::Upsert
            && let toml_edit::Value::InlineTable(additions) = &value
        {
            for (key, addition) in additions.iter() {
                element.insert(key, toml_edit::Item::Value(addition.clone()));
            }
            return Ok(());
        }
        *element = table_from_value(value, key_path)?;
        return Ok(());
    }
    let element = array_of_tables_element(array, index, key_path)?;
    apply_in_table(element, rest, key_path, value, merge_strategy)
}

/// Returns the table at `index`, appending an empty one when `index` equals the length.
fn array_of_tables_element<'a>(
    array: &'a mut toml_edit::ArrayOfTables,
    index: usize,
    key_path: &str,
) -> Result<&'a mut toml_edit::Table, (i64, String)> {
    if index == array.len() {
        array.push(toml_edit::Table::new());
    }
    let len = array.len();
    array
        .get_mut(index)
        .ok_or_else(|| index_out_of_range(key_path, index, len))
}

fn apply_in_array(
    array: &mut toml_edit::Array,
    index: usize,
    rest: &[KeySegment],
    key_path: &str,
    value: toml_edit::Value,
    merge_strategy: MergeStrategy,
) -> Result<(), (i64, String)> {
    if rest.is_empty() {
        if index == array.len() {
            array.push(value);
            return Ok(());
        }
        let Some(element) = array.get_mut(index) else {
            return Err(index_out_of_range(key_path, index, array.len()));
        };
        if merge_strategy == MergeStrategy::Upsert
            && let toml_edit::Value::InlineTable(additions) = &value
            && let toml_edit::Value::InlineTable(existing) = element
        {
            for (key, addition) in additions.iter() {
                existing.insert(key, addition.clone());
            }
            return Ok(());
        }
        *element = value;
        return Ok(());
    }
    if index == array.len() {
        array.push(toml_edit::Value::InlineTable(toml_edit::InlineTable::new()));
    }
    let len = array.len();
    let element = array
        .get_mut(index)
        .ok_or_else(|| index_out_of_range(key_path, index, len))?;
    let toml_edit::Value::InlineTable(inner) = element else {
        return Err(not_a_container(key_path, &format!("[{index}]"), "a table"));
    };
    apply_in_table(inner, rest, key_path, value, merge_strategy)
}

fn table_from_value(
    value: toml_edit::Value,
    key_path: &str,
) -> Result<toml_edit::Table, (i64, String)> {
    match value {
        toml_edit::Value::InlineTable(table) => Ok(table.into_table()),
        other => Err((
            -32602,
            format!("invalid value for `{key_path}`: `{other}` is not a table"),
        )),
    }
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

#[cfg(test)]
mod tests {
    use super::{completed_thread_item, stub_thread_item};
    use tekvra_protocol::{TodoItem, TodoStatus, ToolOutput};

    #[test]
    fn todo_list_completion_is_a_native_dynamic_tool_call() {
        let output = ToolOutput::TodoList {
            todos: vec![
                TodoItem {
                    content: "Wire the queue".to_string(),
                    status: TodoStatus::InProgress,
                    active_form: Some("Wiring the queue".to_string()),
                },
                TodoItem {
                    content: "Document it".to_string(),
                    status: TodoStatus::Pending,
                    active_form: None,
                },
                TodoItem {
                    content: "Ship it".to_string(),
                    status: TodoStatus::Completed,
                    active_form: None,
                },
            ],
        };
        let item = completed_thread_item("item_7", "ignored fallback text", Some(&output));
        assert_eq!(
            serde_json::to_value(&item).expect("serialize"),
            serde_json::json!({
                "type": "dynamicToolCall",
                "id": "item_7",
                "tool": "todo_write",
                "arguments": { "todos": [
                    { "content": "Wire the queue", "status": "in_progress", "activeForm": "Wiring the queue" },
                    { "content": "Document it", "status": "pending" },
                    { "content": "Ship it", "status": "completed" }
                ] },
                "status": "completed",
                "success": true
            })
        );
    }

    #[test]
    fn tool_call_start_stays_the_generic_command_stub() {
        let item = stub_thread_item("item_7", "tool_call");
        let value = serde_json::to_value(&item).expect("serialize");
        assert_eq!(value["type"], "commandExecution");
        assert_eq!(value["status"], "inProgress");
    }

    #[test]
    fn plain_text_completion_is_still_an_agent_message() {
        let item = completed_thread_item("item_8", "done", None);
        assert_eq!(
            serde_json::to_value(&item).expect("serialize"),
            serde_json::json!({ "type": "agentMessage", "id": "item_8", "text": "done" })
        );
    }

    #[test]
    fn key_path_segments_include_array_indices() {
        use super::{KeySegment, parse_key_path};
        let segments = parse_key_path("providers.openai.accounts[0].api_key").expect("parse");
        assert_eq!(
            segments,
            vec![
                KeySegment::Name("providers".to_string()),
                KeySegment::Name("openai".to_string()),
                KeySegment::Name("accounts".to_string()),
                KeySegment::Index(0),
                KeySegment::Name("api_key".to_string()),
            ]
        );
        assert_eq!(
            parse_key_path("accounts[2]").expect("parse"),
            vec![
                KeySegment::Name("accounts".to_string()),
                KeySegment::Index(2)
            ]
        );
        for bad in [
            "",
            ".",
            "[0]",
            "accounts[]",
            "accounts[x]",
            "accounts[0",
            "accounts[0]x",
        ] {
            assert!(parse_key_path(bad).is_err(), "`{bad}` must be refused");
        }
    }

    #[test]
    fn document_edit_creates_and_updates_array_entries() {
        use super::{MergeStrategy, apply_document_edit, json_to_toml_value};
        use serde_json::json;

        // A leaf index appends a whole account as `[[providers.openai.accounts]]`.
        let mut doc: toml_edit::DocumentMut = "version = 2\n".parse().expect("document");
        let account = json_to_toml_value(&json!({ "name": "primary" }), "k").expect("value");
        apply_document_edit(
            &mut doc,
            "providers.openai.accounts[0]",
            account,
            MergeStrategy::Replace,
        )
        .expect("append account");
        let text = doc.to_string();
        assert!(text.contains("[[providers.openai.accounts]]"), "{text}");
        let parsed: toml::Value = toml::from_str(&text).expect("valid TOML");
        assert_eq!(
            parsed["providers"]["openai"]["accounts"][0]["name"].as_str(),
            Some("primary")
        );

        // A nested path reaches into that entry; an upsert merges keys into it.
        let key = json_to_toml_value(&json!("sk-1"), "k").expect("value");
        apply_document_edit(
            &mut doc,
            "providers.openai.accounts[0].api_key",
            key,
            MergeStrategy::Replace,
        )
        .expect("set key");
        let env =
            json_to_toml_value(&json!({ "api_key_env": "OPENAI_API_KEY" }), "k").expect("value");
        apply_document_edit(
            &mut doc,
            "providers.openai.accounts[0]",
            env,
            MergeStrategy::Upsert,
        )
        .expect("upsert");
        let parsed: toml::Value = toml::from_str(&doc.to_string()).expect("valid TOML");
        let account = &parsed["providers"]["openai"]["accounts"][0];
        assert_eq!(account["name"].as_str(), Some("primary"));
        assert_eq!(account["api_key"].as_str(), Some("sk-1"));
        assert_eq!(account["api_key_env"].as_str(), Some("OPENAI_API_KEY"));

        // Scalars, gaps, and non-table parents are refused without touching the document.
        let before = doc.to_string();
        let scalar = json_to_toml_value(&json!("scalar"), "k").expect("value");
        let err = apply_document_edit(
            &mut doc,
            "providers.openai.accounts[1]",
            scalar,
            MergeStrategy::Replace,
        )
        .expect_err("array of tables takes tables only");
        assert_eq!(err.0, -32602);
        assert!(err.1.contains("is not a table"), "{err:?}");
        let key = json_to_toml_value(&json!("sk-2"), "k").expect("value");
        let err = apply_document_edit(
            &mut doc,
            "providers.openai.accounts[5].api_key",
            key,
            MergeStrategy::Replace,
        )
        .expect_err("index past the end");
        assert_eq!(err.0, -32602);
        assert!(err.1.contains("out of range"), "{err:?}");
        let key = json_to_toml_value(&json!("sk-3"), "k").expect("value");
        let err = apply_document_edit(&mut doc, "version.api_key", key, MergeStrategy::Replace)
            .expect_err("scalar parent");
        assert_eq!(err.0, -32602);
        assert!(err.1.contains("is not a table"), "{err:?}");
        assert_eq!(doc.to_string(), before);

        // An inline `accounts = [{ ... }]` array is indexed the same way.
        let mut doc: toml_edit::DocumentMut =
            "version = 2\n[providers.openai]\naccounts = [{ name = \"backup\" }]\n"
                .parse()
                .expect("document");
        let key = json_to_toml_value(&json!("sk-4"), "k").expect("value");
        apply_document_edit(
            &mut doc,
            "providers.openai.accounts[0].api_key",
            key,
            MergeStrategy::Replace,
        )
        .expect("set key in inline array");
        let account = json_to_toml_value(&json!({ "name": "third" }), "k").expect("value");
        apply_document_edit(
            &mut doc,
            "providers.openai.accounts[1]",
            account,
            MergeStrategy::Replace,
        )
        .expect("append to inline array");
        let parsed: toml::Value = toml::from_str(&doc.to_string()).expect("valid TOML");
        let accounts = parsed["providers"]["openai"]["accounts"]
            .as_array()
            .expect("array");
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[0]["api_key"].as_str(), Some("sk-4"));
        assert_eq!(accounts[1]["name"].as_str(), Some("third"));
    }
}
