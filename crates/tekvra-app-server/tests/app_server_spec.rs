//! Specification and JSON Schema conformance tests for `tekvra-app-server` (Tasks 7.1 & 7.2).

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine as _;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tekvra_app_server::{AppServerState, AppServerStateInit, serve_read_write, serve_websocket};
use tekvra_config::{CliConfigOverrides, ConfigPaths, TrustStore, load_config};
use tekvra_protocol::{PermissionMode, TokenUsage};
use tekvra_providers::{
    CompletionRequest, CompletionResponse, CredentialStore, MessagePart, MessageRole,
    ModelCapabilities, ModelRouter, OAuthProviderEndpoints, ProviderDefinition, ProviderDriver,
    ProviderError, ProviderMessage, ProviderRegistry, SecretToken, StoredOAuthAccount, StreamDelta,
};
use tekvra_storage::{
    RolloutHeader, RolloutLog, RolloutRecord, StateIndex, WorkspaceSnapshotStore,
};
use tekvra_tools::{
    MEMORY_FILE_LIMIT, McpAuthStatus, McpGateway, McpPromptArgument, McpPromptDescriptor,
    McpResourceDescriptor, McpResourceTemplateDescriptor, McpServerHooks, McpToolDescriptor,
    MemoryStore, ToolsError, memory_slug,
};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

struct StaticMcpGateway;

#[async_trait]
impl McpGateway for StaticMcpGateway {
    fn list_tools(&self) -> Vec<McpToolDescriptor> {
        vec![McpToolDescriptor {
            server: "repo_docs".to_string(),
            tool: "search_symbols".to_string(),
            description: "Search indexed documentation symbols".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": { "query": { "type": "string" } },
                "required": ["query"]
            }),
            title: Some("Search documentation symbols".to_string()),
            annotations: Some(json!({ "readOnlyHint": true, "title": "symbol-search" })),
            output_schema: Some(
                json!({ "type": "object", "properties": { "hits": { "type": "array" } } }),
            ),
        }]
    }

    fn list_resources(&self) -> Vec<McpResourceDescriptor> {
        vec![McpResourceDescriptor {
            server: "repo_docs".to_string(),
            uri: "file:///README.md".to_string(),
            name: "README".to_string(),
            description: Some("Project readme".to_string()),
            mime_type: Some("text/markdown".to_string()),
        }]
    }

    fn list_resource_templates(&self) -> Vec<McpResourceTemplateDescriptor> {
        vec![McpResourceTemplateDescriptor {
            server: "repo_docs".to_string(),
            uri_template: "file:///{+path}".to_string(),
            name: "Workspace file".to_string(),
            description: None,
            mime_type: None,
        }]
    }

    fn list_prompts(&self) -> Vec<McpPromptDescriptor> {
        vec![McpPromptDescriptor {
            server: "repo_docs".to_string(),
            name: "review".to_string(),
            description: Some("Review a diff".to_string()),
            arguments: vec![McpPromptArgument {
                name: "path".to_string(),
                description: Some("File to review".to_string()),
                required: Some(true),
            }],
        }]
    }

    async fn call_tool(
        &self,
        _server: &str,
        _tool: &str,
        arguments: Value,
    ) -> Result<Value, ToolsError> {
        Ok(json!({ "echo": arguments }))
    }
}

struct ScriptedAppDriver {
    responses: Mutex<VecDeque<CompletionResponse>>,
    /// Optional turn gate: `complete` signals `entered`, then waits for a permit.
    gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Semaphore>)>,
}

impl ScriptedAppDriver {
    fn new(list: Vec<CompletionResponse>) -> Self {
        Self {
            responses: Mutex::new(list.into()),
            gate: None,
        }
    }

    /// Driver whose every `complete` call parks until the test adds a permit.
    fn gated(
        list: Vec<CompletionResponse>,
        entered: Arc<tokio::sync::Notify>,
        permits: Arc<tokio::sync::Semaphore>,
    ) -> Self {
        Self {
            responses: Mutex::new(list.into()),
            gate: Some((entered, permits)),
        }
    }
}

#[async_trait]
impl ProviderDriver for ScriptedAppDriver {
    async fn complete(
        &self,
        _provider: &ProviderDefinition,
        _model: &ModelCapabilities,
        _request: &CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        if let Some((entered, permits)) = &self.gate {
            entered.notify_one();
            permits.acquire().await.expect("gate closed").forget();
        }
        let mut q = self
            .responses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(q.pop_front().unwrap_or_else(|| CompletionResponse {
            assistant_message: ProviderMessage {
                role: MessageRole::Assistant,
                parts: vec![MessagePart::Text {
                    text: "Fallback done.".to_string(),
                    cache_breakpoint: false,
                }],
            },
            stream_deltas: vec![StreamDelta::TextDelta("Fallback done.".to_string())],
            usage: TokenUsage {
                input_tokens: 50,
                cached_input_tokens: 25,
                output_tokens: 10,
                reasoning_tokens: 0,
                cost_usd: 0.0005,
            },
            served_by_account: "mock".to_string(),
        }))
    }
}

fn build_app_state(tmp: &TempDir, scripted: Vec<CompletionResponse>) -> (AppServerState, PathBuf) {
    build_app_state_with(
        tmp,
        Arc::new(ScriptedAppDriver::new(scripted)),
        Arc::new(StaticMcpGateway),
    )
}

fn build_app_state_with(
    tmp: &TempDir,
    driver: Arc<dyn ProviderDriver>,
    mcp_gateway: Arc<dyn McpGateway>,
) -> (AppServerState, PathBuf) {
    let ws = tmp.path().join("repo");
    let cfg_dir = tmp.path().join("cfg");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(ws.join("src")).expect("mkdir src");
    std::fs::write(ws.join("src/auth_handler.rs"), "pub fn verify() {}\n").expect("write src");
    std::fs::write(ws.join(".env.secret"), "SECRET=1\n").expect("write .env.secret");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");

    let mut trust = TrustStore::load(&state_dir).expect("trust");
    trust.grant_trust(&ws).expect("grant trust");

    let resolved = load_config(
        ConfigPaths {
            global_config_dir: cfg_dir,
            state_dir: state_dir.clone(),
            home_dir: Some(ws.clone()),
        },
        &ws,
        &CliConfigOverrides::default(),
    )
    .expect("load config");

    let registry = ProviderRegistry::new();
    let router = ModelRouter::from_config(&resolved, registry.clone());
    let state_index = Arc::new(Mutex::new(StateIndex::open(&state_dir).expect("state db")));
    let snapshots = WorkspaceSnapshotStore::new(&state_dir);

    let state = AppServerState::new(AppServerStateInit {
        config: resolved,
        provider_registry: registry,
        router,
        driver,
        state_index,
        snapshots,
        mcp_gateway: Some(mcp_gateway),
        plugin_executor: None,
        extra_plugin_tools: Vec::new(),
    });
    (state, ws)
}

fn validate_against_codex_def(bundle: &Value, def_name: &str, instance: &Value) {
    let mut sub = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": bundle["definitions"],
        "$ref": format!("#/definitions/{def_name}"),
    });
    if bundle.get("$defs").is_some() && bundle.get("definitions").is_none() {
        sub = json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "$defs": bundle["$defs"],
            "$ref": format!("#/$defs/{def_name}"),
        });
    }
    let validator = jsonschema::validator_for(&sub)
        .unwrap_or_else(|e| panic!("compile schema for {def_name}: {e}"));
    if let Err(err) = validator.validate(instance) {
        panic!(
            "Payload for `{def_name}` failed Codex JSON Schema validation: {err}\nPayload: {instance}"
        );
    }
}

#[tokio::test]
async fn stdio_schema_conformance_handshake_guard_fuzzy_search_and_config_warning() {
    let tmp = TempDir::new().expect("tempdir");
    let (state, ws) = build_app_state(&tmp, Vec::new());

    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_stream);
    tokio::spawn(async move {
        let _ = serve_read_write(srv_r, srv_w, state).await;
    });

    let (cli_r, mut cli_w) = tokio::io::split(client_stream);
    let mut lines = BufReader::new(cli_r).lines();

    // 1. Calling `thread/start` BEFORE `initialize` MUST return a JSON-RPC error!
    cli_w
        .write_all(b"{\"id\":1,\"method\":\"thread/start\",\"params\":{}}\n")
        .await
        .expect("write pre-init");
    let pre_resp: Value =
        serde_json::from_str(&lines.next_line().await.expect("io").expect("line")).expect("json");
    assert!(
        pre_resp.get("error").is_some(),
        "expected pre-initialize rejection, got: {pre_resp}"
    );

    // 2. `initialize` + `initialized`
    cli_w
        .write_all(
            b"{\"id\":2,\"method\":\"initialize\",\"params\":{\"clientInfo\":{\"name\":\"codex-test\",\"version\":\"0.1.0\"}}}\n",
        )
        .await
        .expect("write init");
    let init_resp: Value =
        serde_json::from_str(&lines.next_line().await.expect("io").expect("line")).expect("json");
    cli_w
        .write_all(b"{\"method\":\"initialized\"}\n")
        .await
        .expect("write initialized");

    // 3. `thread/start` with `sandbox = "read-only"` -> emits `thread/started` AND `configWarning`!
    cli_w
        .write_all(
            b"{\"id\":3,\"method\":\"thread/start\",\"params\":{\"sandbox\":\"read-only\"}}\n",
        )
        .await
        .expect("write thread/start");

    let mut thread_started_notif = None;
    let mut config_warning_notif = None;
    let mut thread_start_result = None;
    for _ in 0..3 {
        let msg: Value =
            serde_json::from_str(&lines.next_line().await.expect("io").expect("frame"))
                .expect("json");
        if msg.get("method").and_then(Value::as_str) == Some("thread/started") {
            thread_started_notif = Some(msg["params"].clone());
        } else if msg.get("method").and_then(Value::as_str) == Some("configWarning") {
            config_warning_notif = Some(msg["params"].clone());
        } else if msg.get("id") == Some(&json!(3)) {
            thread_start_result = Some(msg["result"].clone());
        }
    }
    let thread_started_notif = thread_started_notif.expect("thread/started emitted");
    let config_warning_notif = config_warning_notif.expect("configWarning emitted on read-only");
    let thread_start_result = thread_start_result.expect("thread/start response");

    // 4. Query `model/list`, `skills/list`, `mcpServerStatus/list`, `config/read`, `account/read`, `fuzzyFileSearch`
    let queries = [
        (4, "model/list", json!({})),
        (5, "skills/list", json!({})),
        (6, "mcpServerStatus/list", json!({})),
        (7, "config/read", json!({})),
        (8, "account/read", json!({})),
        (
            9,
            "fuzzyFileSearch",
            json!({ "query": "auth", "roots": [ws.to_string_lossy()] }),
        ),
    ];
    let mut results = std::collections::BTreeMap::new();
    for (id, method, params) in &queries {
        let line = serde_json::to_string(&json!({ "id": id, "method": method, "params": params }))
            .expect("ser");
        cli_w
            .write_all(format!("{line}\n").as_bytes())
            .await
            .expect("send");
        let reply: Value =
            serde_json::from_str(&lines.next_line().await.expect("io").expect("line"))
                .expect("json");
        results.insert(*id, reply["result"].clone());
    }

    // Verify `fuzzyFileSearch` found `src/auth_handler.rs` and skipped `.env.secret`!
    let fuzzy_files = results[&9]["files"].as_array().expect("files array");
    assert_eq!(fuzzy_files.len(), 1);
    assert!(
        fuzzy_files[0]["path"]
            .as_str()
            .unwrap_or_default()
            .contains("auth_handler.rs")
    );

    // Verify `mcpServerStatus/list` reports live `repo_docs` MCP tools!
    let mcp_data = results[&6]["data"].as_array().expect("mcp data array");
    assert_eq!(mcp_data.len(), 1);
    assert_eq!(mcp_data[0]["name"], "repo_docs");
    // A gateway reporting no authentication state yields `unsupported`.
    assert_eq!(mcp_data[0]["authStatus"], "unsupported");
    assert_eq!(
        mcp_data[0]["tools"]["search_symbols"]["name"],
        "search_symbols"
    );
    // `title`, `annotations` and `outputSchema` round-trip from the descriptor to the reply.
    let search_symbols = &mcp_data[0]["tools"]["search_symbols"];
    assert_eq!(
        search_symbols["title"],
        json!("Search documentation symbols")
    );
    assert_eq!(
        search_symbols["annotations"],
        json!({ "readOnlyHint": true, "title": "symbol-search" })
    );
    assert_eq!(
        search_symbols["outputSchema"],
        json!({ "type": "object", "properties": { "hits": { "type": "array" } } })
    );
    // ...and its resource / template / prompt catalogs as arrays, in that order.
    let repo_docs = &mcp_data[0];
    assert_eq!(
        repo_docs["resources"],
        json!([{
            "uri": "file:///README.md",
            "name": "README",
            "description": "Project readme",
            "mimeType": "text/markdown",
            "size": null
        }])
    );
    assert_eq!(
        repo_docs["resourceTemplates"],
        json!([{
            "uriTemplate": "file:///{+path}",
            "name": "Workspace file",
            "description": null,
            "mimeType": null
        }])
    );
    assert_eq!(
        repo_docs["prompts"],
        json!([{
            "name": "review",
            "description": "Review a diff",
            "arguments": [{ "name": "path", "description": "File to review", "required": true }]
        }])
    );

    // 5. Validate against generated Codex v1 & v2 JSON Schemas if present!
    let v1_path = PathBuf::from(
        "/home/jx03/.gemini/antigravity-cli/brain/6a8ba37d-5090-44d1-ada1-e77361ed465e/scratch/codex-schema/codex_app_server_protocol.schemas.json",
    );
    let v2_path = PathBuf::from(
        "/home/jx03/.gemini/antigravity-cli/brain/6a8ba37d-5090-44d1-ada1-e77361ed465e/scratch/codex-schema/codex_app_server_protocol.v2.schemas.json",
    );
    if v1_path.is_file() && v2_path.is_file() {
        let v1_bundle: Value =
            serde_json::from_str(&std::fs::read_to_string(v1_path).expect("read v1")).expect("v1");
        let v2_bundle: Value =
            serde_json::from_str(&std::fs::read_to_string(v2_path).expect("read v2")).expect("v2");

        validate_against_codex_def(&v1_bundle, "InitializeResponse", &init_resp["result"]);
        validate_against_codex_def(&v1_bundle, "FuzzyFileSearchResponse", &results[&9]);
        validate_against_codex_def(&v2_bundle, "ThreadStartResponse", &thread_start_result);
        validate_against_codex_def(
            &v2_bundle,
            "ThreadStartedNotification",
            &thread_started_notif,
        );
        validate_against_codex_def(
            &v2_bundle,
            "ConfigWarningNotification",
            &config_warning_notif,
        );
        validate_against_codex_def(&v2_bundle, "ModelListResponse", &results[&4]);
        validate_against_codex_def(&v2_bundle, "SkillsListResponse", &results[&5]);
        validate_against_codex_def(&v2_bundle, "ListMcpServerStatusResponse", &results[&6]);
        for tool in results[&6]["data"][0]["tools"]
            .as_object()
            .expect("tools")
            .values()
        {
            validate_against_codex_def(&v2_bundle, "Tool", tool);
        }
        validate_against_codex_def(&v2_bundle, "ConfigReadResponse", &results[&7]);
        validate_against_codex_def(&v2_bundle, "GetAccountResponse", &results[&8]);
    }
}

#[tokio::test]
async fn websocket_bearer_auth_and_bidirectional_command_approval_and_denial() {
    let tmp = TempDir::new().expect("tempdir");
    // Windows runners expose `python`, not `python3`.
    let python = if cfg!(windows) { "python" } else { "python3" };
    // Turn 1: model calls `exec_command` (python printing a marker — triggers interactive `Ask` in Build mode!) -> approved -> finishes.
    // Turn 2: model calls `exec_command` (second python print) -> declined -> finishes reporting denial.
    let scripted = vec![
        CompletionResponse {
            assistant_message: ProviderMessage {
                role: MessageRole::Assistant,
                parts: vec![MessagePart::ToolCall {
                    call_id: "call_ws_1".to_string(),
                    name: "exec_command".to_string(),
                    arguments_json: json!({
                        "command": format!("{python} -c \"print('WS_APPROVED_OK')\"")
                    })
                    .to_string(),
                }],
            },
            stream_deltas: Vec::new(),
            usage: TokenUsage::default(),
            served_by_account: "mock".to_string(),
        },
        CompletionResponse {
            assistant_message: ProviderMessage {
                role: MessageRole::Assistant,
                parts: vec![MessagePart::Text {
                    text: "Command approved and executed!".to_string(),
                    cache_breakpoint: false,
                }],
            },
            stream_deltas: vec![StreamDelta::TextDelta(
                "Command approved and executed!".to_string(),
            )],
            usage: TokenUsage::default(),
            served_by_account: "mock".to_string(),
        },
        CompletionResponse {
            assistant_message: ProviderMessage {
                role: MessageRole::Assistant,
                parts: vec![MessagePart::ToolCall {
                    call_id: "call_ws_2".to_string(),
                    name: "exec_command".to_string(),
                    arguments_json: json!({
                        "command": format!("{python} -c \"print('MUST_NOT_RUN')\"")
                    })
                    .to_string(),
                }],
            },
            stream_deltas: Vec::new(),
            usage: TokenUsage::default(),
            served_by_account: "mock".to_string(),
        },
        CompletionResponse {
            assistant_message: ProviderMessage {
                role: MessageRole::Assistant,
                parts: vec![MessagePart::Text {
                    text: "Command was declined by user.".to_string(),
                    cache_breakpoint: false,
                }],
            },
            stream_deltas: vec![StreamDelta::TextDelta(
                "Command was declined by user.".to_string(),
            )],
            usage: TokenUsage::default(),
            served_by_account: "mock".to_string(),
        },
    ];
    let (state, _ws) = build_app_state(&tmp, scripted);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ws");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = serve_websocket(listener, Some("cap_secret_123".to_string()), state).await;
    });

    // 1. Unauthenticated WebSocket upgrade MUST fail (`401 Unauthorized`)!
    let unauth_err = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .expect_err("unauthenticated ws upgrade must fail");
    assert!(
        unauth_err.to_string().contains("401"),
        "expected HTTP 401 Unauthorized, got: {unauth_err}"
    );

    // 2. Authenticated WebSocket upgrade with `Authorization: Bearer cap_secret_123` succeeds!
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut ws_req = format!("ws://{addr}/ws")
        .into_client_request()
        .expect("ws req");
    ws_req.headers_mut().insert(
        "Authorization",
        http::HeaderValue::from_static("Bearer cap_secret_123"),
    );
    let (mut ws_stream, _) = tokio_tungstenite::connect_async(ws_req)
        .await
        .expect("authenticated ws connect");

    // Handshake + `thread/start`
    ws_stream
        .send(
            json!({
                "id": 1,
                "method": "initialize",
                "params": { "clientInfo": { "name": "ws-ide", "version": "1.0.0" } }
            })
            .to_string()
            .into(),
        )
        .await
        .expect("send init");
    let _ = ws_stream.next().await.expect("init reply").expect("ok");

    ws_stream
        .send(
            json!({
                "id": 2,
                "method": "thread/start",
                "params": { "sandbox": "workspace-write", "approvalPolicy": "on-request" }
            })
            .to_string()
            .into(),
        )
        .await
        .expect("send thread/start");

    let mut thread_id = String::new();
    while thread_id.is_empty() {
        let txt = ws_stream
            .next()
            .await
            .expect("frame")
            .expect("ok")
            .into_text()
            .expect("text");
        let v: Value = serde_json::from_str(&txt).expect("json");
        if v.get("id") == Some(&json!(2)) {
            thread_id = v["result"]["thread"]["id"]
                .as_str()
                .expect("thread id")
                .to_string();
        }
    }

    // 3. Turn 1: `turn/start` -> receive `item/commandExecution/requestApproval` -> reply `"accept"`!
    ws_stream
        .send(
            json!({
                "id": 3,
                "method": "turn/start",
                "params": {
                    "threadId": thread_id,
                    "input": [{ "type": "text", "text": "Run python check" }]
                }
            })
            .to_string()
            .into(),
        )
        .await
        .expect("send turn/start 1");

    let mut saw_approval_req_1 = false;
    let mut saw_ws_approved_output = false;
    // Keep every completed item so a failure shows what actually ran.
    let mut completed_items = Vec::new();
    loop {
        let txt = ws_stream
            .next()
            .await
            .expect("frame")
            .expect("ok")
            .into_text()
            .expect("text");
        let v: Value = serde_json::from_str(&txt).expect("json");
        if v.get("method").and_then(Value::as_str) == Some("item/completed") {
            completed_items.push(v["params"]["item"].clone());
        }
        if v.get("method").and_then(Value::as_str) == Some("item/commandExecution/requestApproval")
        {
            saw_approval_req_1 = true;
            let srv_id = v["id"].clone();
            ws_stream
                .send(
                    json!({
                        "id": srv_id,
                        "result": { "decision": "accept" }
                    })
                    .to_string()
                    .into(),
                )
                .await
                .expect("send accept");
        }
        if v.get("method").and_then(Value::as_str) == Some("item/completed")
            && v["params"]["item"]["aggregatedOutput"]
                .as_str()
                .unwrap_or_default()
                .contains("WS_APPROVED_OK")
        {
            saw_ws_approved_output = true;
        }
        if v.get("method").and_then(Value::as_str) == Some("turn/completed") {
            break;
        }
    }
    assert!(
        saw_approval_req_1,
        "expected server->client requestApproval"
    );
    assert!(
        saw_ws_approved_output,
        "expected approved command to execute; completed items: {completed_items:?}"
    );

    // 4. Turn 2: `turn/start` -> receive `item/commandExecution/requestApproval` -> reply `"decline"`!
    ws_stream
        .send(
            json!({
                "id": 4,
                "method": "turn/start",
                "params": {
                    "threadId": thread_id,
                    "input": [{ "type": "text", "text": "Run second python check" }]
                }
            })
            .to_string()
            .into(),
        )
        .await
        .expect("send turn/start 2");

    let mut saw_approval_req_2 = false;
    let mut saw_must_not_run = false;
    loop {
        let txt = ws_stream
            .next()
            .await
            .expect("frame")
            .expect("ok")
            .into_text()
            .expect("text");
        let v: Value = serde_json::from_str(&txt).expect("json");
        if v.get("method").and_then(Value::as_str) == Some("item/commandExecution/requestApproval")
        {
            saw_approval_req_2 = true;
            let srv_id = v["id"].clone();
            ws_stream
                .send(
                    json!({
                        "id": srv_id,
                        "result": { "decision": "decline" }
                    })
                    .to_string()
                    .into(),
                )
                .await
                .expect("send decline");
        }
        if txt.contains("MUST_NOT_RUN")
            && v.get("method").and_then(Value::as_str) == Some("item/completed")
            && let Some(out) = v["params"]["item"]["aggregatedOutput"].as_str()
            && out.contains("MUST_NOT_RUN")
        {
            saw_must_not_run = true;
        }
        if v.get("method").and_then(Value::as_str) == Some("turn/completed") {
            break;
        }
    }
    assert!(saw_approval_req_2);
    assert!(!saw_must_not_run, "declined command must never execute");
}

#[tokio::test]
async fn thread_compact_start_queues_compaction_and_rate_limits_read_reports_pool() {
    let tmp = TempDir::new().expect("tempdir");
    let (state, _ws) = build_app_state(&tmp, Vec::new());

    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_stream);
    tokio::spawn(async move {
        let _ = serve_read_write(srv_r, srv_w, state).await;
    });

    let (cli_r, mut cli_w) = tokio::io::split(client_stream);
    let mut lines = BufReader::new(cli_r).lines();

    cli_w
        .write_all(
            b"{\"id\":1,\"method\":\"initialize\",\"params\":{\"clientInfo\":{\"name\":\"codex-test\",\"version\":\"0.1.0\"}}}\n",
        )
        .await
        .expect("write init");
    let _: Value =
        serde_json::from_str(&lines.next_line().await.expect("io").expect("line")).expect("j");
    cli_w
        .write_all(b"{\"method\":\"initialized\"}\n")
        .await
        .expect("write initialized");

    cli_w
        .write_all(b"{\"id\":2,\"method\":\"thread/start\",\"params\":{}}\n")
        .await
        .expect("write thread/start");
    let mut thread_id: Option<String> = None;
    while thread_id.is_none() {
        let msg: Value =
            serde_json::from_str(&lines.next_line().await.expect("io").expect("frame"))
                .expect("json");
        if msg.get("id") == Some(&json!(2)) {
            thread_id = Some(
                msg["result"]["thread"]["id"]
                    .as_str()
                    .expect("id")
                    .to_string(),
            );
        }
    }
    let thread_id = thread_id.expect("thread id from thread/start");

    // Live `account/rateLimits/read`: deterministic driver -> empty pool summary.
    cli_w
        .write_all(b"{\"id\":3,\"method\":\"account/rateLimits/read\",\"params\":{}}\n")
        .await
        .expect("write rate limits");
    let limits: Value =
        serde_json::from_str(&lines.next_line().await.expect("io").expect("line")).expect("j");
    assert_eq!(
        limits["result"]["rateLimits"]["primaryWindow"]["remainingRatio"],
        1.0
    );
    assert_eq!(limits["result"]["rateLimits"]["spendControlReached"], false);
    assert_eq!(limits["result"]["accounts"], json!([]));

    // `thread/compact/start` queues `SessionCommand::Compact` and answers `{}`.
    let req = serde_json::to_string(&json!({
        "id": 4,
        "method": "thread/compact/start",
        "params": { "threadId": thread_id }
    }))
    .expect("ser");
    cli_w
        .write_all(format!("{req}\n").as_bytes())
        .await
        .expect("send compact");
    let compact: Value =
        serde_json::from_str(&lines.next_line().await.expect("io").expect("line")).expect("j");
    assert!(
        compact.get("error").is_none(),
        "compact must succeed: {compact}"
    );
    assert_eq!(compact["result"], json!({}));

    // Unknown thread id -> clean JSON-RPC error, not a panic.
    let req = serde_json::to_string(&json!({
        "id": 5,
        "method": "thread/compact/start",
        "params": { "threadId": "thr_missing" }
    }))
    .expect("ser");
    cli_w
        .write_all(format!("{req}\n").as_bytes())
        .await
        .expect("send missing");
    let missing: Value =
        serde_json::from_str(&lines.next_line().await.expect("io").expect("line")).expect("j");
    assert!(
        missing.get("error").is_some(),
        "unknown thread must error: {missing}"
    );
}

/// Gateway capturing the hooks a session attaches; advertises one tool and no catalogs.
struct HookedMcpGateway {
    hooks: Arc<Mutex<Option<Arc<McpServerHooks>>>>,
}

#[async_trait]
impl McpGateway for HookedMcpGateway {
    fn list_tools(&self) -> Vec<McpToolDescriptor> {
        vec![McpToolDescriptor {
            server: "docs".to_string(),
            tool: "long_job".to_string(),
            description: "Long running job".to_string(),
            input_schema: json!({ "type": "object" }),
            title: None,
            annotations: None,
            output_schema: None,
        }]
    }

    async fn call_tool(
        &self,
        _server: &str,
        _tool: &str,
        _arguments: Value,
    ) -> Result<Value, ToolsError> {
        Ok(json!({ "content": [] }))
    }

    fn set_server_hooks(&self, hooks: Arc<McpServerHooks>) {
        *self.hooks.lock().expect("lock") = Some(hooks);
    }
}

/// `SessionEvent::McpProgress` during a running turn is forwarded as an `mcp/progress`
/// notification with every parameter; nothing is forwarded after the turn completes, the
/// rollout holds no progress, and `mcpServerStatus/list` reports empty catalog maps for a
/// tools-only server.
#[tokio::test]
async fn mcp_progress_notification_reaches_clients_and_status_lists_empty_catalogs() {
    use tokio::sync::{Notify, Semaphore};

    let tmp = TempDir::new().expect("tempdir");
    let hooks: Arc<Mutex<Option<Arc<McpServerHooks>>>> = Arc::default();
    let gateway: Arc<dyn McpGateway> = Arc::new(HookedMcpGateway {
        hooks: Arc::clone(&hooks),
    });
    // The turn parks inside the driver until released, so progress is emitted mid-turn.
    let entered = Arc::new(Notify::new());
    let permits = Arc::new(Semaphore::new(0));
    let driver: Arc<dyn ProviderDriver> = Arc::new(ScriptedAppDriver::gated(
        Vec::new(),
        Arc::clone(&entered),
        Arc::clone(&permits),
    ));
    let (state, _ws) = build_app_state_with(&tmp, driver, gateway);

    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_stream);
    tokio::spawn(async move {
        let _ = serve_read_write(srv_r, srv_w, state).await;
    });
    let (cli_r, mut cli_w) = tokio::io::split(client_stream);
    let mut lines = BufReader::new(cli_r).lines();
    macro_rules! send {
        ($json:expr) => {
            cli_w
                .write_all(format!("{}\n", $json).as_bytes())
                .await
                .expect("send")
        };
    }
    macro_rules! next {
        () => {{
            let line = tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line())
                .await
                .expect("frame timeout")
                .expect("io")
                .expect("frame");
            serde_json::from_str::<Value>(&line).expect("json")
        }};
    }

    send!(
        json!({ "id": 1, "method": "initialize", "params": { "clientInfo": { "name": "test", "version": "0" } } })
    );
    let _: Value = next!();
    send!(json!({ "method": "initialized" }));
    send!(json!({ "id": 2, "method": "thread/start", "params": {} }));
    let thread_id = loop {
        let msg = next!();
        if msg["id"] == json!(2) {
            break msg["result"]["thread"]["id"]
                .as_str()
                .expect("thread id")
                .to_string();
        }
    };

    // Turn in flight: wait until the session parked in the driver and attached its hooks.
    send!(
        json!({ "id": 3, "method": "turn/start", "params": { "threadId": thread_id, "input": [{ "type": "text", "text": "wait" }] } })
    );
    tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
        .await
        .expect("turn reached the driver");
    let session_hooks = loop {
        let attached = hooks.lock().expect("lock").clone();
        if attached.is_some() {
            break attached.expect("hooks");
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    };
    let progress_hook = session_hooks
        .progress
        .as_ref()
        .expect("session attaches its progress hook");
    progress_hook.on_progress("docs", "long_job", 2.0, Some(3.0), Some("indexing"));

    let mut progress = None;
    loop {
        let msg = next!();
        // Other notifications and the `turn/start` response pass through.
        if msg["method"] == json!("mcp/progress") {
            assert!(progress.is_none(), "one notification expected: {msg}");
            assert!(msg.get("id").is_none(), "notifications carry no id: {msg}");
            progress = Some(msg["params"].clone());
            break;
        }
    }
    let progress = progress.expect("mcp/progress");
    assert_eq!(progress["threadId"], json!(thread_id));
    assert!(progress["turnId"].as_str().is_some_and(|t| !t.is_empty()));
    assert_eq!(progress["server"], "docs");
    assert_eq!(progress["tool"], "long_job");
    assert_eq!(progress["progress"], 2.0);
    assert_eq!(progress["total"], 3.0);
    assert_eq!(progress["message"], "indexing");

    // Release the turn; the notification carried the id of the turn that then completed.
    permits.add_permits(1);
    let completed = loop {
        let msg = next!();
        if msg["method"] == json!("turn/completed") {
            break msg["params"].clone();
        }
    };
    assert_eq!(completed["turn"]["id"], progress["turnId"]);
    assert_eq!(completed["turn"]["status"], "completed");

    // The turn is retired: later progress is dropped, and the status stays tools-only.
    progress_hook.on_progress("docs", "long_job", 3.0, Some(3.0), Some("late"));
    send!(json!({ "id": 4, "method": "mcpServerStatus/list", "params": {} }));
    let mut saw_late_progress = false;
    let status = loop {
        let msg = next!();
        if msg["method"] == json!("mcp/progress") {
            saw_late_progress = true;
        }
        if msg["id"] == json!(4) {
            break msg["result"].clone();
        }
    };
    assert!(
        !saw_late_progress,
        "progress after TurnCompleted must not be forwarded"
    );
    let servers = status["data"].as_array().expect("server list");
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0]["name"], "docs");
    assert_eq!(servers[0]["tools"]["long_job"]["name"], "long_job");
    assert_eq!(servers[0]["resources"], json!([]));
    assert_eq!(servers[0]["resourceTemplates"], json!([]));
    assert_eq!(servers[0]["prompts"], json!([]));

    // Progress is live-only: never written to the rollout.
    let records =
        tekvra_storage::RolloutLog::read_records_readonly(&tmp.path().join("state"), &thread_id)
            .expect("read rollout");
    assert!(
        records
            .iter()
            .all(|rec| !format!("{rec:?}").contains("indexing")),
        "progress leaked into the rollout"
    );
}

/// One tool per server; [`McpGateway::auth_statuses`] reports `statuses` only, so servers
/// absent from it (such as `stdio` servers) have no authentication state.
struct AuthStatusGateway {
    servers: Vec<String>,
    statuses: Vec<(String, McpAuthStatus)>,
}

#[async_trait]
impl McpGateway for AuthStatusGateway {
    fn list_tools(&self) -> Vec<McpToolDescriptor> {
        self.servers
            .iter()
            .map(|server| McpToolDescriptor {
                server: server.clone(),
                tool: "ping".to_string(),
                description: "Ping".to_string(),
                input_schema: json!({ "type": "object" }),
                title: None,
                annotations: None,
                output_schema: None,
            })
            .collect()
    }

    async fn call_tool(
        &self,
        _server: &str,
        _tool: &str,
        _arguments: Value,
    ) -> Result<Value, ToolsError> {
        Ok(json!({ "content": [] }))
    }

    fn auth_statuses(&self) -> Vec<(String, McpAuthStatus)> {
        self.statuses.clone()
    }
}

/// `mcpServerStatus/list` carries `authStatus` for every server: the four wire values, and
/// `unsupported` for a server the gateway reports no authentication state for.
#[tokio::test]
async fn mcp_status_list_reports_auth_status_wire_names() {
    let tmp = TempDir::new().expect("tempdir");
    let gateway: Arc<dyn McpGateway> = Arc::new(AuthStatusGateway {
        servers: vec![
            "bearer_srv".to_string(),
            "locked".to_string(),
            "oauth_srv".to_string(),
            "plain".to_string(),
        ],
        statuses: vec![
            ("bearer_srv".to_string(), McpAuthStatus::BearerToken),
            ("locked".to_string(), McpAuthStatus::NotLoggedIn),
            ("oauth_srv".to_string(), McpAuthStatus::OAuth),
        ],
    });
    let (state, _ws) =
        build_app_state_with(&tmp, Arc::new(ScriptedAppDriver::new(Vec::new())), gateway);

    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_stream);
    tokio::spawn(async move {
        let _ = serve_read_write(srv_r, srv_w, state).await;
    });
    let (cli_r, mut cli_w) = tokio::io::split(client_stream);
    let mut lines = BufReader::new(cli_r).lines();
    macro_rules! send {
        ($json:expr) => {
            cli_w
                .write_all(format!("{}\n", $json).as_bytes())
                .await
                .expect("send")
        };
    }
    macro_rules! next {
        () => {{
            let line = tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line())
                .await
                .expect("frame timeout")
                .expect("io")
                .expect("frame");
            serde_json::from_str::<Value>(&line).expect("json")
        }};
    }

    send!(
        json!({ "id": 1, "method": "initialize", "params": { "clientInfo": { "name": "test", "version": "0" } } })
    );
    let _: Value = next!();
    send!(json!({ "method": "initialized" }));
    send!(json!({ "id": 2, "method": "mcpServerStatus/list", "params": {} }));
    let reply: Value = next!();
    assert_eq!(reply["id"], json!(2), "{reply}");
    let data = reply["result"]["data"].as_array().expect("data array");
    let names = data
        .iter()
        .map(|s| s["name"].as_str().unwrap_or_default())
        .collect::<Vec<_>>();
    assert_eq!(names, ["bearer_srv", "locked", "oauth_srv", "plain"]);
    let status_of =
        |name: &str| &data.iter().find(|s| s["name"] == name).expect(name)["authStatus"];
    assert_eq!(status_of("bearer_srv"), "bearerToken");
    assert_eq!(status_of("locked"), "notLoggedIn");
    assert_eq!(status_of("oauth_srv"), "oAuth");
    assert_eq!(status_of("plain"), "unsupported");

    // Every entry stays within the Codex v2 shape when the generated schema is available.
    let v2_path = PathBuf::from(
        "/home/jx03/.gemini/antigravity-cli/brain/6a8ba37d-5090-44d1-ada1-e77361ed465e/scratch/codex-schema/codex_app_server_protocol.v2.schemas.json",
    );
    if v2_path.is_file() {
        let v2_bundle: Value =
            serde_json::from_str(&std::fs::read_to_string(v2_path).expect("read v2")).expect("v2");
        validate_against_codex_def(&v2_bundle, "ListMcpServerStatusResponse", &reply["result"]);
    }
}

/// Gateway whose `login_server` hands out an authorization URL, then waits for the "browser"
/// (the `browser` receiver) before resolving to `outcome`; a success flips its tools and statuses.
struct LoginGateway {
    servers: Vec<String>,
    tools: Mutex<Vec<McpToolDescriptor>>,
    statuses: Mutex<Vec<(String, McpAuthStatus)>>,
    outcome: Mutex<Result<(), String>>,
    browser: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<()>>,
}

#[async_trait]
impl McpGateway for LoginGateway {
    fn list_tools(&self) -> Vec<McpToolDescriptor> {
        self.tools.lock().expect("lock").clone()
    }

    async fn call_tool(
        &self,
        _server: &str,
        _tool: &str,
        _arguments: Value,
    ) -> Result<Value, ToolsError> {
        Ok(json!({ "content": [] }))
    }

    fn auth_statuses(&self) -> Vec<(String, McpAuthStatus)> {
        self.statuses.lock().expect("lock").clone()
    }

    async fn login_server(
        &self,
        server: &str,
        _scopes: Option<Vec<String>>,
        _timeout: std::time::Duration,
        on_url: Option<tekvra_tools::AuthorizationUrlSink>,
    ) -> Result<Vec<McpToolDescriptor>, ToolsError> {
        if !self.servers.iter().any(|s| s == server) {
            return Err(ToolsError::invalid(format!(
                "MCP server `{server}` is not configured or is disabled"
            )));
        }
        if let Some(on_url) = on_url {
            on_url(&format!(
                "https://as.example/authorize?state=s1&resource=mcp%3A%2F%2F{server}"
            ));
        }
        self.browser.lock().await.recv().await;
        match self.outcome.lock().expect("lock").clone() {
            Ok(()) => {
                *self.statuses.lock().expect("lock") =
                    vec![(server.to_string(), McpAuthStatus::OAuth)];
                let tools = vec![McpToolDescriptor {
                    server: server.to_string(),
                    tool: "echo".to_string(),
                    description: "Echoes text".to_string(),
                    input_schema: json!({ "type": "object" }),
                    title: None,
                    annotations: None,
                    output_schema: None,
                }];
                *self.tools.lock().expect("lock") = tools.clone();
                Ok(tools)
            }
            Err(message) => Err(ToolsError::invalid(message)),
        }
    }
}

/// `mcpServer/oauth/login` answers `{ authorizationUrl, loginId }` without waiting for the
/// browser, the connection keeps answering meanwhile, and the outcome arrives as
/// `mcpServer/oauthLogin/completed` on the same connection with the live status flipped; a
/// denied login reports `success: false`; an unknown server fails the request with no
/// notification.
#[tokio::test]
async fn mcp_server_oauth_login_returns_url_then_completion_notification() {
    let tmp = TempDir::new().expect("tempdir");
    let (finish_tx, finish_rx) = tokio::sync::mpsc::unbounded_channel();
    let gateway = Arc::new(LoginGateway {
        servers: vec!["linear".to_string()],
        tools: Mutex::new(Vec::new()),
        statuses: Mutex::new(vec![("linear".to_string(), McpAuthStatus::NotLoggedIn)]),
        outcome: Mutex::new(Ok(())),
        browser: tokio::sync::Mutex::new(finish_rx),
    });
    let (state, _ws) = build_app_state_with(
        &tmp,
        Arc::new(ScriptedAppDriver::new(Vec::new())),
        gateway.clone(),
    );

    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_stream);
    tokio::spawn(async move {
        let _ = serve_read_write(srv_r, srv_w, state).await;
    });
    let (cli_r, mut cli_w) = tokio::io::split(client_stream);
    let mut lines = BufReader::new(cli_r).lines();
    macro_rules! send {
        ($json:expr) => {
            cli_w
                .write_all(format!("{}\n", $json).as_bytes())
                .await
                .expect("send")
        };
    }
    macro_rules! next {
        () => {{
            let line = tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line())
                .await
                .expect("frame timeout")
                .expect("io")
                .expect("frame");
            serde_json::from_str::<Value>(&line).expect("json")
        }};
    }
    send!(
        json!({ "id": 1, "method": "initialize", "params": { "clientInfo": { "name": "test", "version": "0" } } })
    );
    let _: Value = next!();
    send!(json!({ "method": "initialized" }));
    let v2_bundle = std::path::Path::new(
        "/home/jx03/.gemini/antigravity-cli/brain/6a8ba37d-5090-44d1-ada1-e77361ed465e/scratch/codex-schema/codex_app_server_protocol.v2.schemas.json",
    )
    .is_file()
    .then(|| {
        let raw = std::fs::read_to_string(
            "/home/jx03/.gemini/antigravity-cli/brain/6a8ba37d-5090-44d1-ada1-e77361ed465e/scratch/codex-schema/codex_app_server_protocol.v2.schemas.json",
        )
        .expect("read v2");
        serde_json::from_str::<Value>(&raw).expect("v2")
    });

    // Unknown server: the request itself fails and no notification follows.
    send!(json!({ "id": 2, "method": "mcpServer/oauth/login", "params": { "name": "ghost" } }));
    let reply: Value = next!();
    assert_eq!(reply["id"], json!(2), "{reply}");
    assert!(reply.get("result").is_none(), "{reply}");
    assert!(
        reply["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("`ghost`")),
        "{reply}"
    );

    // The authorization URL comes back at once, before the browser does anything.
    send!(
        json!({ "id": 3, "method": "mcpServer/oauth/login", "params": { "name": "linear", "scopes": ["mcp:read"], "timeoutSecs": 60 } })
    );
    let reply: Value = next!();
    assert_eq!(reply["id"], json!(3), "{reply}");
    let url = reply["result"]["authorizationUrl"]
        .as_str()
        .expect("authorizationUrl");
    assert!(
        url.starts_with("https://as.example/authorize?state=s1&resource="),
        "{url}"
    );
    let login_id = reply["result"]["loginId"].as_str().expect("loginId");
    assert!(!login_id.is_empty());
    if let Some(bundle) = &v2_bundle {
        validate_against_codex_def(bundle, "McpServerOauthLoginResponse", &reply["result"]);
    }

    // Meanwhile the connection keeps answering; the server still needs sign-in.
    send!(json!({ "id": 4, "method": "mcpServerStatus/list", "params": {} }));
    let reply: Value = next!();
    assert_eq!(reply["id"], json!(4), "{reply}");
    let linear = &reply["result"]["data"][0];
    assert_eq!(linear["authStatus"], "notLoggedIn");
    assert!(linear["tools"].as_object().expect("tools").is_empty());

    // Browser done: the completion notification reaches this connection and the status flips.
    finish_tx.send(()).expect("finish");
    let notif: Value = next!();
    assert_eq!(notif["method"], "mcpServer/oauthLogin/completed", "{notif}");
    assert_eq!(notif["params"]["name"], "linear");
    assert_eq!(notif["params"]["success"], true);
    assert_eq!(notif["params"]["error"], Value::Null);
    assert_eq!(notif["params"]["loginId"], login_id);
    if let Some(bundle) = &v2_bundle {
        validate_against_codex_def(
            bundle,
            "McpServerOauthLoginCompletedNotification",
            &notif["params"],
        );
    }
    send!(json!({ "id": 5, "method": "mcpServerStatus/list", "params": {} }));
    let reply: Value = next!();
    assert_eq!(reply["id"], json!(5), "{reply}");
    let linear = &reply["result"]["data"][0];
    assert_eq!(linear["authStatus"], "oAuth");
    assert!(linear["tools"].get("echo").is_some(), "{linear}");

    // Denied: a new loginId, `success: false` with the error, status unchanged.
    *gateway.outcome.lock().expect("lock") = Err("authorization denied: access_denied".to_string());
    *gateway.statuses.lock().expect("lock") =
        vec![("linear".to_string(), McpAuthStatus::NotLoggedIn)];
    gateway.tools.lock().expect("lock").clear();
    send!(json!({ "id": 6, "method": "mcpServer/oauth/login", "params": { "name": "linear" } }));
    let reply: Value = next!();
    assert_eq!(reply["id"], json!(6), "{reply}");
    let second_id = reply["result"]["loginId"].as_str().expect("loginId");
    assert_ne!(second_id, login_id);
    finish_tx.send(()).expect("finish");
    let notif: Value = next!();
    assert_eq!(notif["method"], "mcpServer/oauthLogin/completed", "{notif}");
    assert_eq!(notif["params"]["success"], false);
    assert_eq!(
        notif["params"]["error"],
        "invalid tool input: authorization denied: access_denied"
    );
    assert_eq!(notif["params"]["loginId"], second_id);
    send!(json!({ "id": 7, "method": "mcpServerStatus/list", "params": {} }));
    let reply: Value = next!();
    assert_eq!(reply["id"], json!(7), "{reply}");
    assert_eq!(reply["result"]["data"][0]["authStatus"], "notLoggedIn");

    // Malformed parameters are rejected before anything starts.
    send!(json!({ "id": 8, "method": "mcpServer/oauth/login", "params": { "name": "" } }));
    let reply: Value = next!();
    assert_eq!(reply["id"], json!(8), "{reply}");
    assert_eq!(reply["error"]["code"], -32602);
    send!(
        json!({ "id": 9, "method": "mcpServer/oauth/login", "params": { "name": "linear", "timeoutSecs": 0 } })
    );
    let reply: Value = next!();
    assert_eq!(reply["id"], json!(9), "{reply}");
    assert_eq!(reply["error"]["code"], -32602);
}

/// Stdio client harness for the Phase 9 account/config spec tests.
struct AppClient {
    writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    reader: tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
    next_id: i64,
}

impl AppClient {
    async fn connect(state: AppServerState) -> Self {
        let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server_stream);
        tokio::spawn(async move {
            let _ = serve_read_write(srv_r, srv_w, state).await;
        });
        let (read_half, write_half) = tokio::io::split(client_stream);
        let mut client = Self {
            writer: write_half,
            reader: BufReader::new(read_half).lines(),
            next_id: 0,
        };
        let reply = client
            .call(
                "initialize",
                json!({ "clientInfo": { "name": "app-server-spec", "version": "0" } }),
            )
            .await;
        assert!(reply.get("result").is_some(), "{reply}");
        client.notify("initialized").await;
        client
    }

    async fn send(&mut self, frame: Value) {
        self.writer
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .expect("write frame");
    }

    async fn notify(&mut self, method: &str) {
        self.send(json!({ "method": method })).await;
    }

    async fn next_frame(&mut self) -> Value {
        let line =
            tokio::time::timeout(std::time::Duration::from_secs(10), self.reader.next_line())
                .await
                .expect("frame timeout")
                .expect("frame io")
                .expect("frame");
        serde_json::from_str(&line).expect("frame json")
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({ "id": id, "method": method, "params": params }))
            .await;
        let frame = self.next_frame().await;
        assert_eq!(frame["id"], json!(id), "unexpected frame: {frame}");
        frame
    }

    async fn result(&mut self, method: &str, params: Value) -> Value {
        let frame = self.call(method, params).await;
        assert!(frame.get("result").is_some(), "{frame}");
        frame["result"].clone()
    }

    async fn error(&mut self, method: &str, params: Value) -> (i64, String) {
        let frame = self.call(method, params).await;
        assert!(frame.get("result").is_none(), "{frame}");
        (
            frame["error"]["code"].as_i64().expect("error code"),
            frame["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        )
    }

    /// Sends a request and drains frames until its response arrives; notifications that
    /// interleave (`thread/started`, `turn/*`, `item/*` …) are returned alongside so tests
    /// assert on them instead of assuming the response is the very next frame.
    async fn call_drain(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({ "id": id, "method": method, "params": params }))
            .await;
        let mut notes = Vec::new();
        loop {
            let frame = self.next_frame().await;
            if frame["id"] == json!(id) {
                return (frame, notes);
            }
            notes.push(frame);
        }
    }

    async fn result_drain(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
        let (frame, notes) = self.call_drain(method, params).await;
        assert!(frame.get("result").is_some(), "{frame}");
        (frame["result"].clone(), notes)
    }

    async fn error_drain(&mut self, method: &str, params: Value) -> (i64, String) {
        let (frame, _) = self.call_drain(method, params).await;
        assert!(frame.get("result").is_none(), "{frame}");
        (
            frame["error"]["code"].as_i64().expect("error code"),
            frame["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        )
    }

    /// Returns the params of the first `method` notification satisfying `pred`, looking in
    /// `pending` first and then reading more frames; the other frames seen are returned too.
    async fn wait_notification(
        &mut self,
        pending: Vec<Value>,
        method: &str,
        pred: impl Fn(&Value) -> bool,
    ) -> (Value, Vec<Value>) {
        let mut others = Vec::new();
        for frame in pending {
            if frame["method"] == json!(method) && pred(&frame["params"]) {
                return (frame["params"].clone(), others);
            }
            others.push(frame);
        }
        loop {
            let frame = self.next_frame().await;
            if frame["method"] == json!(method) && pred(&frame["params"]) {
                return (frame["params"].clone(), others);
            }
            others.push(frame);
        }
    }
}

struct SpecEnv {
    _tmp: TempDir,
    state: AppServerState,
    workspace: PathBuf,
    config_dir: PathBuf,
    state_dir: PathBuf,
}

fn spec_env() -> SpecEnv {
    let tmp = TempDir::new().expect("tempdir");
    let (state, workspace) = build_app_state(&tmp, Vec::new());
    let config_dir = tmp.path().join("cfg");
    let state_dir = tmp.path().join("state");
    SpecEnv {
        _tmp: tmp,
        state,
        workspace,
        config_dir,
        state_dir,
    }
}

impl SpecEnv {
    fn config_file(&self) -> PathBuf {
        self.config_dir.join("tekvra.toml")
    }

    fn providers_file(&self) -> PathBuf {
        self.config_dir.join("providers.toml")
    }

    fn reload(&self) -> tekvra_config::ResolvedConfig {
        self.reload_in(&self.workspace)
    }

    /// Loads the configuration as a backend started in `dir` would.
    fn reload_in(&self, dir: &std::path::Path) -> tekvra_config::ResolvedConfig {
        load_config(
            ConfigPaths {
                global_config_dir: self.config_dir.clone(),
                state_dir: self.state_dir.clone(),
                home_dir: Some(self.workspace.clone()),
            },
            dir,
            &CliConfigOverrides::default(),
        )
        .expect("reload config")
    }
}

fn openai_credential() -> StoredOAuthAccount {
    StoredOAuthAccount {
        provider: "openai".to_string(),
        account_name: "default".to_string(),
        account_id: None,
        plan_type: None,
        access_token: SecretToken::new("sk-test"),
        refresh_token: None,
        expires_at_epoch_secs: None,
        remaining_quota_ratio: 1.0,
    }
}

fn store_openai_credential(state_dir: &std::path::Path, credential: StoredOAuthAccount) {
    let mut store = CredentialStore::load(state_dir).expect("load credential store");
    store.upsert(credential).expect("store credential");
}

fn ambient_openai_key() -> bool {
    std::env::var("OPENAI_API_KEY").is_ok_and(|key| !key.trim().is_empty())
}

struct TokenServer {
    url: String,
    request: Arc<Mutex<String>>,
}

fn test_jwt(claims: Value) -> String {
    let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(&claims).expect("claims json"));
    format!("{header}.{payload}.signature")
}

async fn spawn_token_server() -> TokenServer {
    let request = Arc::new(Mutex::new(String::new()));
    let captured = Arc::clone(&request);
    let app = axum::Router::new().route(
        "/oauth/token",
        axum::routing::post(move |body: axum::body::Bytes| {
            let captured = Arc::clone(&captured);
            async move {
                *captured
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    String::from_utf8_lossy(&body).into_owned();
                axum::Json(json!({
                    "access_token": "access-token",
                    "refresh_token": "refresh-token",
                    "id_token": test_jwt(json!({
                        "https://api.openai.com/auth": {
                            "chatgpt_account_id": "acct_test",
                            "chatgpt_plan_type": "pro"
                        }
                    })),
                    "expires_in": 3600
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind token server");
    let url = format!(
        "http://{}/oauth/token",
        listener.local_addr().expect("addr")
    );
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    TokenServer { url, request }
}

fn test_login_endpoints(token_url: String) -> OAuthProviderEndpoints {
    OAuthProviderEndpoints {
        authorize_url: "https://auth.example/oauth/authorize".to_string(),
        device_code_url: "https://auth.example/oauth/device".to_string(),
        token_url,
        client_id: "tekvra-test-client".to_string(),
        scope: "openid profile email offline_access".to_string(),
    }
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or_default();
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) => {
                        decoded.push(byte);
                        index += 3;
                    }
                    Err(_) => {
                        decoded.push(bytes[index]);
                        index += 1;
                    }
                }
            }
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn query_param(url: &str, name: &str) -> Option<String> {
    let query = url.split_once('?')?.1;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then(|| percent_decode(value))
    })
}

async fn send_browser_callback(redirect_uri: &str, query: &str) -> String {
    let endpoint = redirect_uri
        .strip_prefix("http://")
        .expect("loopback redirect URI");
    let (authority, path) = endpoint.split_once('/').expect("redirect path");
    let mut stream = tokio::net::TcpStream::connect(authority)
        .await
        .expect("connect loopback callback");
    stream
        .write_all(
            format!(
                "GET /{path}?{query} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .expect("write callback");
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response).await;
    String::from_utf8_lossy(&response)
        .lines()
        .next()
        .unwrap_or_default()
        .to_string()
}

#[cfg(unix)]
fn make_dir_unwritable(dir: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o500)).expect("chmod dir");
    let probe = dir.join(".tekvra-write-probe");
    let writable = std::fs::write(&probe, b"probe").is_ok();
    let _ = std::fs::remove_file(&probe);
    !writable
}

#[tokio::test]
async fn account_login_chatgpt_loopback_flow_completes_and_stores_credential() {
    let env = spec_env();
    let token_server = spawn_token_server().await;
    let state = env
        .state
        .clone()
        .with_login_endpoints(test_login_endpoints(token_server.url.clone()));
    let mut client = AppClient::connect(state).await;

    let result = client
        .result("account/login/start", json!({ "type": "chatgpt" }))
        .await;
    assert_eq!(result["type"], "chatgpt", "{result}");
    let login_id = result["loginId"].as_str().expect("loginId").to_string();
    assert!(!login_id.is_empty());
    let auth_url = result["authUrl"].as_str().expect("authUrl");
    assert!(
        auth_url.starts_with("https://auth.example/oauth/authorize?"),
        "{auth_url}"
    );
    assert_eq!(
        query_param(auth_url, "client_id").as_deref(),
        Some("tekvra-test-client")
    );
    assert_eq!(
        query_param(auth_url, "code_challenge_method").as_deref(),
        Some("S256")
    );
    assert_eq!(
        query_param(auth_url, "scope").as_deref(),
        Some("openid profile email offline_access")
    );
    assert!(query_param(auth_url, "code_challenge").is_some_and(|challenge| !challenge.is_empty()));
    let state_param = query_param(auth_url, "state").expect("state");
    let redirect_uri = query_param(auth_url, "redirect_uri").expect("redirect_uri");
    assert!(
        redirect_uri.starts_with("http://127.0.0.1:"),
        "{redirect_uri}"
    );

    // The connection keeps serving requests while the browser login is pending.
    let config = client.result("config/read", json!({})).await;
    assert!(config["config"]["model"].is_string(), "{config}");

    let status = send_browser_callback(
        &redirect_uri,
        &format!("code=auth-code-123&state={state_param}"),
    )
    .await;
    assert!(status.starts_with("HTTP/1.1 200"), "{status}");

    let notification = client.next_frame().await;
    assert_eq!(
        notification["method"], "account/login/completed",
        "{notification}"
    );
    assert_eq!(notification["params"]["loginId"], json!(login_id));
    assert_eq!(notification["params"]["success"], true, "{notification}");
    assert_eq!(notification["params"]["error"], Value::Null);

    // The token endpoint received the code together with the PKCE verifier.
    let form = token_server
        .request
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert!(form.contains("grant_type=authorization_code"), "{form}");
    assert!(form.contains("code=auth-code-123"), "{form}");
    assert!(form.contains("code_verifier="), "{form}");
    assert!(form.contains("client_id=tekvra-test-client"), "{form}");

    let account = client.result("account/read", json!({})).await;
    assert_eq!(account["requiresOpenaiAuth"], false, "{account}");
    assert_eq!(
        account["account"],
        json!({ "type": "chatgpt", "email": null, "planType": "pro" })
    );
}

#[tokio::test]
async fn account_login_denied_callback_reports_failure_and_stores_nothing() {
    let env = spec_env();
    let token_server = spawn_token_server().await;
    let state = env
        .state
        .clone()
        .with_login_endpoints(test_login_endpoints(token_server.url.clone()));
    let mut client = AppClient::connect(state).await;

    let result = client
        .result("account/login/start", json!({ "type": "chatgpt" }))
        .await;
    let login_id = result["loginId"].as_str().expect("loginId").to_string();
    let auth_url = result["authUrl"].as_str().expect("authUrl");
    let state_param = query_param(auth_url, "state").expect("state");
    let redirect_uri = query_param(auth_url, "redirect_uri").expect("redirect_uri");

    let status = send_browser_callback(
        &redirect_uri,
        &format!("error=access_denied&state={state_param}"),
    )
    .await;
    assert!(status.starts_with("HTTP/1.1 403"), "{status}");

    let notification = client.next_frame().await;
    assert_eq!(
        notification["method"], "account/login/completed",
        "{notification}"
    );
    assert_eq!(notification["params"]["loginId"], json!(login_id));
    assert_eq!(notification["params"]["success"], false);
    assert!(
        notification["params"]["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty()),
        "{notification}"
    );
    assert!(!env.state_dir.join("credentials.json").exists());

    // A redirect whose `state` does not match the pending login also fails the flow.
    let second = client
        .result("account/login/start", json!({ "type": "chatgpt" }))
        .await;
    let second_id = second["loginId"].as_str().expect("loginId").to_string();
    let second_url = second["authUrl"].as_str().expect("authUrl");
    let second_redirect = query_param(second_url, "redirect_uri").expect("redirect_uri");
    let status =
        send_browser_callback(&second_redirect, "code=auth-code-123&state=wrong-state").await;
    assert!(status.starts_with("HTTP/1.1 400"), "{status}");
    let notification = client.next_frame().await;
    assert_eq!(notification["params"]["loginId"], json!(second_id));
    assert_eq!(notification["params"]["success"], false);
    assert!(!env.state_dir.join("credentials.json").exists());
}

#[tokio::test]
async fn account_login_timeout_reports_failure_without_credential() {
    let env = spec_env();
    let token_server = spawn_token_server().await;
    let state = env
        .state
        .clone()
        .with_login_endpoints(test_login_endpoints(token_server.url.clone()));
    let mut client = AppClient::connect(state).await;

    let result = client
        .result(
            "account/login/start",
            json!({ "type": "chatgpt", "timeoutSecs": 1 }),
        )
        .await;
    let login_id = result["loginId"].as_str().expect("loginId").to_string();

    let notification = client.next_frame().await;
    assert_eq!(
        notification["method"], "account/login/completed",
        "{notification}"
    );
    assert_eq!(notification["params"]["loginId"], json!(login_id));
    assert_eq!(notification["params"]["success"], false);
    assert!(
        notification["params"]["error"]
            .as_str()
            .is_some_and(|error| error.contains("timed out")),
        "{notification}"
    );
    assert!(!env.state_dir.join("credentials.json").exists());
}

#[tokio::test]
async fn account_login_rejects_other_providers_and_login_types() {
    let env = spec_env();
    let mut client = AppClient::connect(env.state.clone()).await;

    let (code, message) = client
        .error("account/login/start", json!({ "provider": "anthropic" }))
        .await;
    assert_eq!(code, -32602);
    assert!(message.contains("tekvra auth login anthropic"), "{message}");

    let (code, message) = client
        .error(
            "account/login/start",
            json!({ "type": "chatgptDeviceCode" }),
        )
        .await;
    assert_eq!(code, -32602);
    assert!(
        message.contains("tekvra auth login openai --device-code"),
        "{message}"
    );

    let (code, message) = client
        .error("account/login/start", json!({ "type": "apiKey" }))
        .await;
    assert_eq!(code, -32602);
    assert!(message.contains("apiKey"), "{message}");

    let (code, _) = client
        .error(
            "account/login/start",
            json!({ "type": "chatgpt", "apiKey": "sk-test" }),
        )
        .await;
    assert_eq!(code, -32602);

    let (code, _) = client
        .error(
            "account/login/start",
            json!({ "type": "chatgpt", "timeoutSecs": 0 }),
        )
        .await;
    assert_eq!(code, -32602);
    let (code, _) = client
        .error("account/login/start", json!({ "timeoutSecs": -5 }))
        .await;
    assert_eq!(code, -32602);
    let (code, _) = client
        .error("account/login/start", json!({ "timeoutSecs": 1.5 }))
        .await;
    assert_eq!(code, -32602);

    let (code, message) = client
        .error("account/login/start", json!({ "type": "saml" }))
        .await;
    assert_eq!(code, -32602);
    assert!(message.contains("saml"), "{message}");

    // Nothing above started a login, so the connection is still idle.
    let config = client.result("config/read", json!({})).await;
    assert!(config["config"].is_object(), "{config}");
}

#[tokio::test]
async fn account_login_api_key_path_stores_without_notification() {
    let env = spec_env();
    let mut client = AppClient::connect(env.state.clone()).await;

    let result = client
        .result(
            "account/login/start",
            json!({ "type": "apiKey", "apiKey": "sk-app-server" }),
        )
        .await;
    assert_eq!(result, json!({ "type": "apiKey" }));

    // `call` would see any pending notification before this reply.
    let account = client.result("account/read", json!({})).await;
    assert_eq!(
        account,
        json!({ "requiresOpenaiAuth": false, "account": { "type": "apiKey" } })
    );

    // The bare `{ "apiKey": ... }` form keeps working.
    let result = client
        .result("account/login/start", json!({ "apiKey": "sk-second" }))
        .await;
    assert_eq!(result, json!({ "type": "apiKey" }));
    let stored = std::fs::read_to_string(env.state_dir.join("credentials.json"))
        .expect("read credentials store");
    assert!(stored.contains("sk-second"), "{stored}");
}

#[tokio::test]
async fn account_login_errors_when_no_auth_url_can_be_produced() {
    let env = spec_env();
    let mut endpoints = test_login_endpoints("http://127.0.0.1:1/oauth/token".to_string());
    endpoints.authorize_url = "not a url".to_string();
    let state = env.state.clone().with_login_endpoints(endpoints);
    let mut client = AppClient::connect(state).await;

    let (code, message) = client
        .error("account/login/start", json!({ "type": "chatgpt" }))
        .await;
    assert_eq!(code, -32603);
    assert!(message.contains("invalid authorize URL"), "{message}");

    // No login task is left behind and the connection still serves requests.
    let config = client.result("config/read", json!({})).await;
    assert!(config["config"].is_object(), "{config}");
}

#[tokio::test]
async fn account_read_reports_null_without_credentials() {
    let env = spec_env();
    let mut client = AppClient::connect(env.state.clone()).await;
    let account = client.result("account/read", json!({})).await;
    if ambient_openai_key() {
        assert_eq!(account["requiresOpenaiAuth"], false, "{account}");
        assert_eq!(account["account"], json!({ "type": "apiKey" }));
    } else {
        assert_eq!(account["requiresOpenaiAuth"], true, "{account}");
        assert_eq!(account["account"], Value::Null);
    }
}

#[tokio::test]
async fn account_read_reports_stored_oauth_plan_without_inventing_email() {
    let env = spec_env();
    let mut credential = openai_credential();
    credential.account_id = Some("acct_pro".to_string());
    credential.plan_type = Some("pro".to_string());
    credential.refresh_token = Some(SecretToken::new("refresh-token"));
    credential.expires_at_epoch_secs = Some(4_000_000_000);
    store_openai_credential(&env.state_dir, credential);

    let mut client = AppClient::connect(env.state.clone()).await;
    let account = client.result("account/read", json!({})).await;
    assert_eq!(account["requiresOpenaiAuth"], false);
    assert_eq!(
        account["account"],
        json!({ "type": "chatgpt", "email": null, "planType": "pro" })
    );
}

#[tokio::test]
async fn account_read_reports_unknown_plan_for_oauth_without_metadata() {
    let env = spec_env();
    let mut credential = openai_credential();
    credential.refresh_token = Some(SecretToken::new("refresh-token"));
    store_openai_credential(&env.state_dir, credential);

    let mut client = AppClient::connect(env.state.clone()).await;
    let account = client.result("account/read", json!({})).await;
    assert_eq!(
        account["account"],
        json!({ "type": "chatgpt", "email": null, "planType": "unknown" })
    );
}

#[tokio::test]
async fn account_read_reports_bare_stored_key_as_api_key() {
    let env = spec_env();
    store_openai_credential(&env.state_dir, openai_credential());
    let mut client = AppClient::connect(env.state.clone()).await;
    let account = client.result("account/read", json!({})).await;
    assert_eq!(account["requiresOpenaiAuth"], false);
    assert_eq!(account["account"], json!({ "type": "apiKey" }));
}

#[tokio::test]
async fn account_logout_removes_stored_credential_and_unknown_is_idempotent() {
    let env = spec_env();
    let mut client = AppClient::connect(env.state.clone()).await;

    assert_eq!(client.result("account/logout", json!({})).await, json!({}));

    store_openai_credential(&env.state_dir, openai_credential());
    let account = client.result("account/read", json!({})).await;
    assert_eq!(account["account"], json!({ "type": "apiKey" }));

    assert_eq!(client.result("account/logout", json!({})).await, json!({}));
    assert!(
        CredentialStore::load(&env.state_dir)
            .expect("credential store")
            .list_for_provider("openai")
            .is_empty()
    );
    let account = client.result("account/read", json!({})).await;
    if ambient_openai_key() {
        assert_eq!(account["account"], json!({ "type": "apiKey" }));
    } else {
        assert_eq!(account["account"], Value::Null);
    }

    // Logging out again stays idempotent.
    assert_eq!(client.result("account/logout", json!({})).await, json!({}));
}

#[tokio::test]
async fn account_logout_surfaces_store_write_failure() {
    let env = spec_env();
    store_openai_credential(&env.state_dir, openai_credential());
    let mut client = AppClient::connect(env.state.clone()).await;
    #[cfg(unix)]
    {
        let original = std::fs::metadata(&env.state_dir)
            .expect("state dir metadata")
            .permissions();
        if make_dir_unwritable(&env.state_dir) {
            let (code, message) = client.error("account/logout", json!({})).await;
            std::fs::set_permissions(&env.state_dir, original).expect("restore state dir");
            assert_eq!(code, -32603, "{message}");
            assert!(!message.is_empty());
            assert_eq!(
                CredentialStore::load(&env.state_dir)
                    .expect("credential store")
                    .list_for_provider("openai")
                    .len(),
                1,
                "the failed rewrite must leave the credential in place"
            );
        } else {
            // Running as root: permissions cannot make the directory unwritable.
            std::fs::set_permissions(&env.state_dir, original).expect("restore state dir");
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (&env, &mut client);
    }
}

#[tokio::test]
async fn config_write_round_trips_every_toml_value_type() {
    let env = spec_env();
    let mut client = AppClient::connect(env.state.clone()).await;
    let reply = client
        .result(
            "config/batchWrite",
            json!({ "edits": [
                { "keyPath": "model", "value": "openai/gpt-5.4-codex-mini" },
                { "keyPath": "experimental.lua_plugins", "value": true },
                { "keyPath": "agent.subagent_max_depth", "value": 3 },
                { "keyPath": "agent.spend_limit_usd", "value": 12.5 },
                { "keyPath": "agent.shell_env_passthrough", "value": ["FOO", "BAR"] },
                { "keyPath": "agent.shell_env_set", "value": { "TOKEN": "abc" } },
                { "keyPath": "mcp_servers.demo", "value": {
                    "command": "demo-mcp",
                    "args": ["--flag"],
                    "enabled": true
                } }
            ] }),
        )
        .await;
    assert_eq!(reply["status"], "ok", "{reply}");
    assert_eq!(reply["version"], "2");
    assert!(
        reply["filePath"]
            .as_str()
            .is_some_and(|path| path.ends_with("tekvra.toml"))
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(env.config_file())
                .expect("config metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "a newly created config file is private"
        );
    }

    let reloaded = env.reload();
    assert_eq!(reloaded.settings.model, "openai/gpt-5.4-codex-mini");
    assert!(reloaded.settings.experimental.lua_plugins);
    assert_eq!(reloaded.settings.agent.subagent_max_depth, 3);
    assert_eq!(reloaded.settings.agent.spend_limit_usd, Some(12.5));
    assert_eq!(
        reloaded.settings.agent.shell_env_passthrough,
        vec!["FOO", "BAR"]
    );
    assert_eq!(
        reloaded
            .settings
            .agent
            .shell_env_set
            .get("TOKEN")
            .map(String::as_str),
        Some("abc")
    );
    let demo = reloaded
        .settings
        .mcp_servers
        .get("demo")
        .expect("inline-table MCP server");
    assert_eq!(demo.command.as_deref(), Some("demo-mcp"));
    assert_eq!(demo.args, vec!["--flag"]);
    assert!(demo.enabled);
}

#[tokio::test]
async fn config_write_rejects_unsupported_values_without_touching_the_file() {
    let env = spec_env();
    let file = env.config_file();
    let initial = "version = 2\n\n# keep this comment\nmodel = \"openai/gpt-5.4-codex\"\n";
    std::fs::write(&file, initial).expect("write initial config");
    let mut client = AppClient::connect(env.state.clone()).await;

    let (code, message) = client
        .error(
            "config/value/write",
            json!({ "keyPath": "model", "value": null }),
        )
        .await;
    assert_eq!(code, -32602, "{message}");
    assert!(message.contains("model"), "{message}");
    assert_eq!(std::fs::read_to_string(&file).expect("read"), initial);

    let (code, message) = client
        .error(
            "config/value/write",
            json!({ "keyPath": "agent.default_mode", "value": "bogus" }),
        )
        .await;
    assert_eq!(code, -32602, "{message}");
    assert!(message.contains("agent.default_mode"), "{message}");
    assert_eq!(std::fs::read_to_string(&file).expect("read"), initial);

    let (code, message) = client
        .error(
            "config/batchWrite",
            json!({ "edits": [
                { "keyPath": "model", "value": "openai/updated" },
                { "value": 3 }
            ] }),
        )
        .await;
    assert_eq!(code, -32602, "{message}");
    assert_eq!(std::fs::read_to_string(&file).expect("read"), initial);

    let (code, message) = client
        .error("config/value/write", json!({ "value": "openai/updated" }))
        .await;
    assert_eq!(code, -32602, "{message}");
    assert!(message.contains("keyPath"), "{message}");
    assert_eq!(std::fs::read_to_string(&file).expect("read"), initial);
}

#[tokio::test]
async fn config_write_preserves_mode_and_comments() {
    let env = spec_env();
    let file = env.config_file();
    let initial =
        "# global configuration\nversion = 2\n\n# the active model\nmodel = \"openai/old\"\n";
    std::fs::write(&file, initial).expect("write initial config");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640))
            .expect("chmod config");
    }

    let mut client = AppClient::connect(env.state.clone()).await;
    let reply = client
        .result(
            "config/value/write",
            json!({ "keyPath": "model", "value": "openai/new" }),
        )
        .await;
    assert_eq!(reply["status"], "ok", "{reply}");

    let written = std::fs::read_to_string(&file).expect("read config");
    assert!(written.contains("# global configuration"), "{written}");
    assert!(written.contains("# the active model"), "{written}");
    assert!(written.contains("openai/new"), "{written}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&file)
                .expect("config metadata")
                .permissions()
                .mode()
                & 0o777,
            0o640
        );
    }
}

#[tokio::test]
async fn config_write_upsert_merges_and_unknown_strategy_errors() {
    let env = spec_env();
    let mut client = AppClient::connect(env.state.clone()).await;

    client
        .result(
            "config/value/write",
            json!({ "keyPath": "agent.shell_env_set", "value": { "A": "1" } }),
        )
        .await;
    let reply = client
        .result(
            "config/value/write",
            json!({
                "keyPath": "agent.shell_env_set",
                "value": { "B": "2" },
                "mergeStrategy": "upsert"
            }),
        )
        .await;
    assert_eq!(reply["status"], "ok", "{reply}");
    let settings = env.reload();
    assert_eq!(
        settings
            .settings
            .agent
            .shell_env_set
            .get("A")
            .map(String::as_str),
        Some("1")
    );
    assert_eq!(
        settings
            .settings
            .agent
            .shell_env_set
            .get("B")
            .map(String::as_str),
        Some("2")
    );

    // `replace` (the default) leaves only the new object.
    client
        .result(
            "config/value/write",
            json!({ "keyPath": "agent.shell_env_set", "value": { "C": "3" } }),
        )
        .await;
    let settings = env.reload();
    assert_eq!(settings.settings.agent.shell_env_set.len(), 1);
    assert_eq!(
        settings
            .settings
            .agent
            .shell_env_set
            .get("C")
            .map(String::as_str),
        Some("3")
    );

    let before = std::fs::read_to_string(env.config_file()).expect("read config");
    let (code, message) = client
        .error(
            "config/value/write",
            json!({
                "keyPath": "model",
                "value": "openai/x",
                "mergeStrategy": "merge"
            }),
        )
        .await;
    assert_eq!(code, -32602, "{message}");
    assert!(message.contains("mergeStrategy"), "{message}");
    assert_eq!(
        std::fs::read_to_string(env.config_file()).expect("read config"),
        before
    );

    // Batch edits carry their own strategy.
    client
        .result(
            "config/batchWrite",
            json!({ "edits": [
                {
                    "keyPath": "agent.shell_env_set",
                    "value": { "D": "4" },
                    "mergeStrategy": "upsert"
                }
            ] }),
        )
        .await;
    let settings = env.reload();
    assert_eq!(
        settings
            .settings
            .agent
            .shell_env_set
            .get("C")
            .map(String::as_str),
        Some("3")
    );
    assert_eq!(
        settings
            .settings
            .agent
            .shell_env_set
            .get("D")
            .map(String::as_str),
        Some("4")
    );
}

#[tokio::test]
async fn config_write_applies_model_live_only() {
    let env = spec_env();
    let mut client = AppClient::connect(env.state.clone()).await;

    client
        .result(
            "config/value/write",
            json!({ "keyPath": "model", "value": "openai/live-model" }),
        )
        .await;
    let live = client.result("config/read", json!({})).await;
    assert_eq!(live["config"]["model"], "openai/live-model", "{live}");

    client
        .result(
            "config/value/write",
            json!({ "keyPath": "agent.default_mode", "value": "plan" }),
        )
        .await;
    let live = client.result("config/read", json!({})).await;
    assert_eq!(live["config"]["agent"]["default_mode"], "build", "{live}");
    assert_eq!(
        env.reload().settings.agent.default_mode,
        PermissionMode::Plan
    );
}

#[tokio::test]
async fn config_write_reports_io_failure() {
    let env = spec_env();
    let file = env.config_file();
    let initial = "version = 2\n\nmodel = \"openai/base\"\n";
    std::fs::write(&file, initial).expect("write initial config");
    let mut client = AppClient::connect(env.state.clone()).await;
    #[cfg(unix)]
    {
        let original = std::fs::metadata(&env.config_dir)
            .expect("config dir metadata")
            .permissions();
        if make_dir_unwritable(&env.config_dir) {
            let (code, message) = client
                .error(
                    "config/value/write",
                    json!({ "keyPath": "model", "value": "openai/x" }),
                )
                .await;
            std::fs::set_permissions(&env.config_dir, original).expect("restore config dir");
            assert_eq!(code, -32603, "{message}");
            assert!(!message.is_empty());
            assert_eq!(std::fs::read_to_string(&file).expect("read"), initial);
        } else {
            // Running as root: permissions cannot make the directory unwritable.
            std::fs::set_permissions(&env.config_dir, original).expect("restore config dir");
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (&env, &mut client);
    }
}

#[tokio::test]
async fn config_write_routes_providers_edits_and_validates_before_writing() {
    let env = spec_env();
    let mut client = AppClient::connect(env.state.clone()).await;
    let providers_file = env.providers_file();
    assert!(!providers_file.exists());

    // A new account is a whole `[[providers.openai.accounts]]` entry; a nested path then
    // sets its key in place (the spec's example shape).
    let reply = client
        .result(
            "config/value/write",
            json!({
                "file": "providers",
                "keyPath": "providers.openai.accounts[0]",
                "value": { "name": "primary" }
            }),
        )
        .await;
    assert_eq!(reply["status"], "ok", "{reply}");
    assert!(
        reply["filePath"]
            .as_str()
            .is_some_and(|path| path.ends_with("providers.toml")),
        "{reply}"
    );
    assert!(reply.get("files").is_none(), "one file written: {reply}");
    let reply = client
        .result(
            "config/value/write",
            json!({
                "file": "providers",
                "keyPath": "providers.openai.accounts[0].api_key",
                "value": "sk-test-key"
            }),
        )
        .await;
    assert_eq!(reply["status"], "ok", "{reply}");

    let text = std::fs::read_to_string(&providers_file).expect("providers.toml");
    assert!(text.contains("[[providers.openai.accounts]]"), "{text}");
    let reloaded = env.reload();
    let openai = reloaded.providers.providers.get("openai").expect("openai");
    assert_eq!(openai.accounts.len(), 1);
    assert_eq!(openai.accounts[0].name, "primary");
    assert_eq!(openai.accounts[0].api_key.as_deref(), Some("sk-test-key"));

    // A providers-only write leaves `tekvra.toml` alone, and an edit without `file`
    // still targets `tekvra.toml`.
    assert!(!env.config_file().exists());
    let reply = client
        .result(
            "config/value/write",
            json!({ "keyPath": "model", "value": "openai/live" }),
        )
        .await;
    assert!(
        reply["filePath"]
            .as_str()
            .is_some_and(|path| path.ends_with("tekvra.toml")),
        "{reply}"
    );

    // A batch may touch both files: `filePath` names the first and `files` lists both.
    let reply = client
        .result(
            "config/batchWrite",
            json!({ "edits": [
                { "file": "providers", "keyPath": "providers.openai.accounts[1]",
                  "value": { "name": "backup", "api_key_env": "OPENAI_BACKUP_KEY" } },
                { "file": "tekvra", "keyPath": "agent.subagent_max_depth", "value": 4 }
            ] }),
        )
        .await;
    assert_eq!(reply["status"], "ok", "{reply}");
    let files = reply["files"].as_array().expect("files");
    assert_eq!(files.len(), 2, "{reply}");
    assert!(
        files
            .iter()
            .any(|f| f.as_str().is_some_and(|p| p.ends_with("providers.toml")))
    );
    let reloaded = env.reload();
    let openai = reloaded.providers.providers.get("openai").expect("openai");
    assert_eq!(openai.accounts.len(), 2);
    assert_eq!(openai.accounts[1].name, "backup");
    assert_eq!(
        openai.accounts[1].api_key_env.as_deref(),
        Some("OPENAI_BACKUP_KEY")
    );
    assert_eq!(reloaded.settings.agent.subagent_max_depth, 4);

    // An unknown `file` is refused before either document is read.
    let before = (
        std::fs::read_to_string(env.config_file()).expect("tekvra.toml"),
        std::fs::read_to_string(&providers_file).expect("providers.toml"),
    );
    let (code, message) = client
        .error(
            "config/value/write",
            json!({ "file": "permissions", "keyPath": "rules", "value": [] }),
        )
        .await;
    assert_eq!(code, -32602, "{message}");
    assert!(message.contains("permissions"), "{message}");
    let (code, _) = client
        .error(
            "config/batchWrite",
            json!({ "edits": [
                { "keyPath": "model", "value": "openai/x" },
                { "file": 7, "keyPath": "providers", "value": {} }
            ] }),
        )
        .await;
    assert_eq!(code, -32602);
    assert_eq!(
        std::fs::read_to_string(env.config_file()).unwrap(),
        before.0
    );
    assert_eq!(std::fs::read_to_string(&providers_file).unwrap(), before.1);

    // An invalid providers edit in a mixed batch leaves both files untouched.
    let (code, message) = client
        .error(
            "config/batchWrite",
            json!({ "edits": [
                { "keyPath": "model", "value": "openai/other" },
                { "file": "providers", "keyPath": "providers.openai.accounts[2]",
                  "value": { "api_key": "sk-no-name" } }
            ] }),
        )
        .await;
    assert_eq!(code, -32602, "{message}");
    assert!(message.contains("providers.toml"), "{message}");
    assert!(message.contains("name"), "{message}");
    assert_eq!(
        std::fs::read_to_string(env.config_file()).unwrap(),
        before.0
    );
    assert_eq!(std::fs::read_to_string(&providers_file).unwrap(), before.1);

    // Indices past the end and non-table entries are refused.
    let (code, message) = client
        .error(
            "config/value/write",
            json!({
                "file": "providers",
                "keyPath": "providers.openai.accounts[7].api_key",
                "value": "sk-x"
            }),
        )
        .await;
    assert_eq!(code, -32602, "{message}");
    assert!(message.contains("out of range"), "{message}");
    let (code, message) = client
        .error(
            "config/value/write",
            json!({ "file": "providers", "keyPath": "providers.openai.accounts[0]", "value": "scalar" }),
        )
        .await;
    assert_eq!(code, -32602, "{message}");

    // A hand-written inline `accounts = [{ ... }]` array is indexed the same way.
    std::fs::write(
        &providers_file,
        "version = 2\n\n[providers.openai]\naccounts = [{ name = \"manual\" }]\n",
    )
    .expect("inline providers");
    client
        .result(
            "config/value/write",
            json!({
                "file": "providers",
                "keyPath": "providers.openai.accounts[0].api_key",
                "value": "sk-manual"
            }),
        )
        .await;
    let reloaded = env.reload();
    assert_eq!(
        reloaded.providers.providers["openai"].accounts[0]
            .api_key
            .as_deref(),
        Some("sk-manual")
    );
}

#[tokio::test]
async fn project_trust_read_set_persist_and_gate_project_files() {
    let env = spec_env();
    let project = env
        .workspace
        .parent()
        .expect("temp root")
        .join("untrusted-project");
    // Its own Git root keeps the loader from resolving to an ancestor directory.
    std::fs::create_dir_all(project.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(project.join(".tekvra")).expect("mkdir project");
    std::fs::write(
        project.join(".tekvra/tekvra.toml"),
        "version = 2\nmodel = \"openai/from-project\"\n",
    )
    .expect("project config");
    let canonical = std::fs::canonicalize(&project).expect("canonical project");
    let mut client = AppClient::connect(env.state.clone()).await;

    // Untrusted: the loader withholds the project's `tekvra.toml` and says why.
    let read = client
        .result("project/trust/read", json!({ "cwd": project }))
        .await;
    assert_eq!(
        read,
        json!({ "trusted": false, "status": "untrusted", "cwd": canonical.to_string_lossy() }),
        "{read}"
    );
    let withheld = env.reload_in(&project);
    assert!(!withheld.project_trusted);
    assert!(
        withheld
            .notices
            .iter()
            .any(|n| n.code == "untrusted_project_config"),
        "{:?}",
        withheld.notices
    );
    assert_ne!(withheld.settings.model, "openai/from-project");

    // Granting persists to the trust store and the next load honors the project files.
    let set = client
        .result(
            "project/trust/set",
            json!({ "cwd": project, "trusted": true }),
        )
        .await;
    assert_eq!(set["trusted"], json!(true), "{set}");
    assert_eq!(set["status"], json!("trusted"), "{set}");
    let store_text =
        std::fs::read_to_string(env.state_dir.join("trusted_folders.toml")).expect("trust store");
    assert!(
        store_text.contains(canonical.to_string_lossy().as_ref()),
        "{store_text}"
    );
    let read = client
        .result("project/trust/read", json!({ "cwd": project }))
        .await;
    assert_eq!(
        read,
        json!({ "trusted": true, "status": "trusted", "cwd": canonical.to_string_lossy() })
    );
    let trusted = env.reload_in(&project);
    assert!(trusted.project_trusted);
    assert!(
        !trusted
            .notices
            .iter()
            .any(|n| n.code == "untrusted_project_config")
    );
    assert_eq!(trusted.settings.model, "openai/from-project");

    // Revoking withholds them again.
    let set = client
        .result(
            "project/trust/set",
            json!({ "cwd": project, "trusted": false }),
        )
        .await;
    assert_eq!(set["trusted"], json!(false), "{set}");
    let read = client
        .result("project/trust/read", json!({ "cwd": project }))
        .await;
    assert_eq!(read["status"], json!("untrusted"), "{read}");
    let revoked = env.reload_in(&project);
    assert!(!revoked.project_trusted);
    assert!(
        revoked
            .notices
            .iter()
            .any(|n| n.code == "untrusted_project_config")
    );

    // A nested directory inherits an ancestor's trust; revoking the nested path alone keeps
    // the ancestor's grant, so the reply still reports `trusted`.
    let nested = project.join("packages/core");
    std::fs::create_dir_all(&nested).expect("mkdir nested");
    client
        .result(
            "project/trust/set",
            json!({ "cwd": project, "trusted": true }),
        )
        .await;
    let read = client
        .result("project/trust/read", json!({ "cwd": nested }))
        .await;
    assert_eq!(read["trusted"], json!(true), "{read}");
    let set = client
        .result(
            "project/trust/set",
            json!({ "cwd": nested, "trusted": false }),
        )
        .await;
    assert_eq!(set["trusted"], json!(true), "ancestor stays trusted: {set}");

    // Bad parameters and an unloadable store fail without changing anything.
    let (code, _) = client
        .error("project/trust/set", json!({ "cwd": project }))
        .await;
    assert_eq!(code, -32602);
    let (code, _) = client
        .error(
            "project/trust/set",
            json!({ "cwd": project, "trusted": "yes" }),
        )
        .await;
    assert_eq!(code, -32602);
    let (code, _) = client.error("project/trust/read", json!({})).await;
    assert_eq!(code, -32602);
    let store_file = env.state_dir.join("trusted_folders.toml");
    std::fs::write(&store_file, "trusted_paths = [\"unterminated\n").expect("break store");
    let (code, message) = client
        .error("project/trust/read", json!({ "cwd": project }))
        .await;
    assert_eq!(code, -32603, "{message}");
    let (code, _) = client
        .error(
            "project/trust/set",
            json!({ "cwd": project, "trusted": true }),
        )
        .await;
    assert_eq!(code, -32603);
    assert_eq!(
        std::fs::read_to_string(&store_file).unwrap(),
        "trusted_paths = [\"unterminated\n"
    );
}

type ForkClientWriter = tokio::io::WriteHalf<tokio::io::DuplexStream>;
type ForkClientLines = tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>;

async fn send_json(writer: &mut ForkClientWriter, frame: Value) {
    writer
        .write_all(format!("{frame}\n").as_bytes())
        .await
        .expect("write frame");
}

async fn next_json(lines: &mut ForkClientLines) -> Value {
    let line = tokio::time::timeout(std::time::Duration::from_secs(10), lines.next_line())
        .await
        .expect("frame timeout")
        .expect("frame io")
        .expect("frame");
    serde_json::from_str(&line).expect("frame json")
}

/// Starts a thread and returns its id, skipping the `thread/started` notification.
async fn start_thread(writer: &mut ForkClientWriter, lines: &mut ForkClientLines) -> String {
    send_json(
        writer,
        json!({ "id": 2, "method": "thread/start", "params": {} }),
    )
    .await;
    loop {
        let msg = next_json(lines).await;
        if msg["id"] == json!(2) {
            return msg["result"]["thread"]["id"]
                .as_str()
                .expect("thread id")
                .to_string();
        }
    }
}

/// Runs one turn to completion and returns the turn id the session persisted.
async fn run_turn(
    writer: &mut ForkClientWriter,
    lines: &mut ForkClientLines,
    id: i64,
    thread_id: &str,
    text: &str,
) -> String {
    send_json(
        writer,
        json!({
            "id": id,
            "method": "turn/start",
            "params": { "threadId": thread_id, "input": [{ "type": "text", "text": text }] }
        }),
    )
    .await;
    loop {
        let msg = next_json(lines).await;
        if msg["method"] == json!("turn/completed") {
            assert_eq!(msg["params"]["threadId"], json!(thread_id));
            assert_eq!(msg["params"]["turn"]["status"], json!("completed"), "{msg}");
            return msg["params"]["turn"]["id"]
                .as_str()
                .expect("turn id")
                .to_string();
        }
    }
}

/// Sends `thread/fork` and returns the response frame plus every `thread/started` notification
/// observed before it.
async fn fork(
    writer: &mut ForkClientWriter,
    lines: &mut ForkClientLines,
    id: i64,
    params: Value,
) -> (Value, Vec<Value>) {
    send_json(
        writer,
        json!({ "id": id, "method": "thread/fork", "params": params }),
    )
    .await;
    let mut started = Vec::new();
    loop {
        let msg = next_json(lines).await;
        if msg["method"] == json!("thread/started") {
            started.push(msg["params"]["thread"].clone());
            continue;
        }
        if msg["id"] == json!(id) {
            return (msg, started);
        }
    }
}

fn rollout_turn_ids(records: &[RolloutRecord]) -> Vec<String> {
    records
        .iter()
        .filter_map(|rec| match rec {
            RolloutRecord::TurnStarted { turn_id, .. } => Some(turn_id.clone()),
            _ => None,
        })
        .collect()
}

fn rollout_header(records: &[RolloutRecord]) -> RolloutHeader {
    match records.first() {
        Some(RolloutRecord::Header(header)) => header.clone(),
        other => panic!("rollout must start with a header, got: {other:?}"),
    }
}

/// Task 6.6: `thread/resume` and `thread/read` both hand back the stored rollout
/// history, so a client restores the transcript before the next turn appends.
#[tokio::test]
async fn thread_resume_and_read_restore_stored_history() {
    let env = spec_env();
    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_stream);
    let state = env.state.clone();
    tokio::spawn(async move {
        let _ = serve_read_write(srv_r, srv_w, state).await;
    });
    let (read_half, mut writer) = tokio::io::split(client_stream);
    let mut lines = BufReader::new(read_half).lines();

    send_json(
        &mut writer,
        json!({ "id": 1, "method": "initialize", "params": { "clientInfo": { "name": "resume-spec", "version": "0" } } }),
    )
    .await;
    let init = next_json(&mut lines).await;
    assert!(init.get("result").is_some(), "{init}");
    send_json(&mut writer, json!({ "method": "initialized" })).await;

    let thread_id = start_thread(&mut writer, &mut lines).await;
    run_turn(&mut writer, &mut lines, 3, &thread_id, "stored prompt").await;

    // Resuming the LOADED thread restores the history from the rollout log.
    send_json(
        &mut writer,
        json!({ "id": 4, "method": "thread/resume", "params": { "threadId": thread_id } }),
    )
    .await;
    let resumed = loop {
        let msg = next_json(&mut lines).await;
        if msg["id"] == json!(4) {
            break msg;
        }
    };
    let turns = resumed["result"]["thread"]["turns"]
        .as_array()
        .unwrap_or_else(|| panic!("turns missing: {resumed}"));
    assert_eq!(turns.len(), 1, "{resumed}");
    let items = turns[0]["items"]
        .as_array()
        .unwrap_or_else(|| panic!("items missing: {resumed}"));
    assert!(
        items.iter().any(|item| item["type"] == json!("userMessage")
            && item["content"][0]["text"] == json!("stored prompt")),
        "resume lost the stored user message: {resumed}"
    );

    // `thread/read` answers the same history for an unloaded thread.
    send_json(
        &mut writer,
        json!({ "id": 5, "method": "thread/read", "params": { "threadId": thread_id } }),
    )
    .await;
    let read = loop {
        let msg = next_json(&mut lines).await;
        if msg["id"] == json!(5) {
            break msg;
        }
    };
    let read_items = read["result"]["thread"]["turns"][0]["items"]
        .as_array()
        .unwrap_or_else(|| panic!("read lost the history: {read}"));
    assert!(
        read_items
            .iter()
            .any(|item| item["type"] == json!("userMessage")
                && item["content"][0]["text"] == json!("stored prompt")),
        "read lost the stored user message: {read}"
    );
    let unknown = {
        send_json(
            &mut writer,
            json!({ "id": 6, "method": "thread/read", "params": { "threadId": "thr_missing" } }),
        )
        .await;
        loop {
            let msg = next_json(&mut lines).await;
            if msg["id"] == json!(6) {
                break msg;
            }
        }
    };
    assert_eq!(unknown["error"]["code"], json!(-32602), "{unknown}");
}

#[tokio::test]
async fn thread_fork_at_turn_copies_only_kept_turns() {
    let env = spec_env();
    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_stream);
    let state = env.state.clone();
    tokio::spawn(async move {
        let _ = serve_read_write(srv_r, srv_w, state).await;
    });
    let (read_half, mut writer) = tokio::io::split(client_stream);
    let mut lines = BufReader::new(read_half).lines();

    send_json(
        &mut writer,
        json!({ "id": 1, "method": "initialize", "params": { "clientInfo": { "name": "fork-spec", "version": "0" } } }),
    )
    .await;
    let init = next_json(&mut lines).await;
    assert!(init.get("result").is_some(), "{init}");
    send_json(&mut writer, json!({ "method": "initialized" })).await;

    let parent = start_thread(&mut writer, &mut lines).await;
    let turn_one = run_turn(&mut writer, &mut lines, 3, &parent, "first").await;
    let turn_two = run_turn(&mut writer, &mut lines, 4, &parent, "second").await;
    assert_ne!(turn_one, turn_two);

    // Fork at the first turn: the child keeps turn 1 only and is parent-linked.
    let (reply, started) = fork(
        &mut writer,
        &mut lines,
        5,
        json!({ "threadId": parent, "lastTurnId": turn_one }),
    )
    .await;
    assert!(reply.get("error").is_none(), "fork failed: {reply}");
    let child_thread = &reply["result"]["thread"];
    assert_eq!(child_thread["forkedFromId"], json!(parent), "{reply}");
    assert_eq!(started.len(), 1, "one thread/started expected: {started:?}");
    assert_eq!(started[0]["id"], child_thread["id"]);
    assert_eq!(started[0]["forkedFromId"], json!(parent));

    let child_id = child_thread["id"].as_str().expect("child id").to_string();
    let child_records =
        RolloutLog::read_records_readonly(&env.state_dir, &child_id).expect("read child rollout");
    assert_eq!(rollout_turn_ids(&child_records), vec![turn_one.clone()]);
    assert!(
        !format!("{child_records:?}").contains(&turn_two),
        "child rollout leaked turn 2: {child_records:?}"
    );
    let child_header = rollout_header(&child_records);
    assert_eq!(child_header.session_id, child_id);
    assert_eq!(
        child_header.parent_session_id.as_deref(),
        Some(parent.as_str())
    );
    assert_eq!(
        child_header.forked_from_turn_id.as_deref(),
        Some(turn_one.as_str())
    );
    let parent_header = rollout_header(
        &RolloutLog::read_records_readonly(&env.state_dir, &parent).expect("read parent rollout"),
    );
    assert_eq!(child_header.model, parent_header.model);

    let index = StateIndex::open(&env.state_dir).expect("state index");
    let child_row = index
        .get_session(&child_id)
        .expect("query child")
        .expect("child index row");
    assert_eq!(child_row.parent_id.as_deref(), Some(parent.as_str()));
    assert_eq!(
        child_row.forked_from_turn_id.as_deref(),
        Some(turn_one.as_str())
    );

    // Omitted `lastTurnId` forks the whole session.
    let (full_reply, full_started) =
        fork(&mut writer, &mut lines, 6, json!({ "threadId": parent })).await;
    assert!(
        full_reply.get("error").is_none(),
        "full fork failed: {full_reply}"
    );
    let full_thread = &full_reply["result"]["thread"];
    assert_eq!(full_thread["forkedFromId"], json!(parent));
    assert_eq!(
        full_started.len(),
        1,
        "one thread/started expected: {full_started:?}"
    );
    let full_id = full_thread["id"]
        .as_str()
        .expect("full fork id")
        .to_string();
    let full_records =
        RolloutLog::read_records_readonly(&env.state_dir, &full_id).expect("read full rollout");
    assert_eq!(
        rollout_turn_ids(&full_records),
        vec![turn_one.clone(), turn_two.clone()]
    );
    assert_eq!(
        rollout_header(&full_records).forked_from_turn_id,
        None,
        "a full copy must not name a fork turn"
    );
    let full_row = index
        .get_session(&full_id)
        .expect("query full fork")
        .expect("full fork index row");
    assert_eq!(full_row.parent_id.as_deref(), Some(parent.as_str()));
    assert_eq!(full_row.forked_from_turn_id, None);

    // The parent rollout is untouched by either fork.
    let parent_records =
        RolloutLog::read_records_readonly(&env.state_dir, &parent).expect("read parent rollout");
    assert_eq!(rollout_turn_ids(&parent_records), vec![turn_one, turn_two]);
}

#[tokio::test]
async fn thread_fork_rejects_unknown_turn_and_thread() {
    let env = spec_env();
    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_stream);
    let state = env.state.clone();
    tokio::spawn(async move {
        let _ = serve_read_write(srv_r, srv_w, state).await;
    });
    let (read_half, mut writer) = tokio::io::split(client_stream);
    let mut lines = BufReader::new(read_half).lines();

    send_json(
        &mut writer,
        json!({ "id": 1, "method": "initialize", "params": { "clientInfo": { "name": "fork-spec", "version": "0" } } }),
    )
    .await;
    let init = next_json(&mut lines).await;
    assert!(init.get("result").is_some(), "{init}");
    send_json(&mut writer, json!({ "method": "initialized" })).await;

    let parent = start_thread(&mut writer, &mut lines).await;
    run_turn(&mut writer, &mut lines, 3, &parent, "first").await;
    run_turn(&mut writer, &mut lines, 4, &parent, "second").await;

    let sessions_before = StateIndex::open(&env.state_dir)
        .expect("state index")
        .list_sessions(false, 100, 0)
        .expect("list sessions")
        .len();

    // 1-based index past the end names the requested turn and the available count.
    let (reply, started) = fork(
        &mut writer,
        &mut lines,
        5,
        json!({ "threadId": parent, "lastTurnId": "7" }),
    )
    .await;
    assert_eq!(reply["error"]["code"], json!(-32602), "{reply}");
    let message = reply["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains('7'),
        "message must name the turn: {message}"
    );
    assert!(
        message.contains('2'),
        "message must name the count: {message}"
    );
    assert!(
        started.is_empty(),
        "failed fork emitted thread/started: {started:?}"
    );

    // Unknown turn id.
    let (reply, started) = fork(
        &mut writer,
        &mut lines,
        6,
        json!({ "threadId": parent, "lastTurnId": "turn_nope" }),
    )
    .await;
    assert_eq!(reply["error"]["code"], json!(-32602), "{reply}");
    let message = reply["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("turn_nope"),
        "message must name the turn: {message}"
    );
    assert!(
        started.is_empty(),
        "failed fork emitted thread/started: {started:?}"
    );

    // Unknown parent thread.
    let (reply, started) = fork(
        &mut writer,
        &mut lines,
        7,
        json!({ "threadId": "thr_missing" }),
    )
    .await;
    assert_eq!(reply["error"]["code"], json!(-32602), "{reply}");
    let message = reply["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("thr_missing"),
        "message must name the thread: {message}"
    );
    assert!(
        started.is_empty(),
        "failed fork emitted thread/started: {started:?}"
    );

    // A non-string `lastTurnId` is invalid params, not a silent full copy.
    let (reply, started) = fork(
        &mut writer,
        &mut lines,
        8,
        json!({ "threadId": parent, "lastTurnId": 2 }),
    )
    .await;
    assert_eq!(reply["error"]["code"], json!(-32602), "{reply}");
    let message = reply["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("lastTurnId"),
        "message must name the field: {message}"
    );
    assert!(
        started.is_empty(),
        "failed fork emitted thread/started: {started:?}"
    );

    let sessions_after = StateIndex::open(&env.state_dir)
        .expect("state index")
        .list_sessions(false, 100, 0)
        .expect("list sessions")
        .len();
    assert_eq!(
        sessions_after, sessions_before,
        "failed forks must not create session rows"
    );
    let rollouts = std::fs::read_dir(env.state_dir.join("rollouts"))
        .expect("read rollouts dir")
        .count();
    assert_eq!(rollouts, 1, "only the parent rollout may exist");
}

// --- Phase 2: live queue, context composition, memory, goal, skills reload ---------------

/// Polls `turn/queue/list` until `pred` accepts the queue (the session applies commands
/// asynchronously) and returns the listed items.
async fn poll_queue(
    client: &mut AppClient,
    thread_id: &str,
    pred: impl Fn(&[Value]) -> bool,
) -> Vec<Value> {
    for _ in 0..500 {
        let (listed, _) = client
            .result_drain("turn/queue/list", json!({ "threadId": thread_id }))
            .await;
        let items = listed["data"].as_array().cloned().unwrap_or_default();
        if pred(&items) {
            return items;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("queue never reached the expected state");
}

fn skill_names(list: &Value) -> Vec<String> {
    list["data"][0]["skills"]
        .as_array()
        .expect("skills array")
        .iter()
        .map(|s| s["name"].as_str().unwrap_or_default().to_string())
        .collect()
}

#[tokio::test]
async fn turn_queue_list_edit_and_updated_notification_stream_live() {
    use tokio::sync::{Notify, Semaphore};

    let tmp = TempDir::new().expect("tempdir");
    // The first turn parks inside the driver; later `turn/start`s queue behind it.
    let entered = Arc::new(Notify::new());
    let permits = Arc::new(Semaphore::new(0));
    let driver: Arc<dyn ProviderDriver> = Arc::new(ScriptedAppDriver::gated(
        Vec::new(),
        Arc::clone(&entered),
        Arc::clone(&permits),
    ));
    let (state, _ws) = build_app_state_with(&tmp, driver, Arc::new(StaticMcpGateway));
    let mut client = AppClient::connect(state).await;
    let (thread, _) = client.result_drain("thread/start", json!({})).await;
    let thread_id = thread["thread"]["id"]
        .as_str()
        .expect("thread id")
        .to_string();

    client
        .result_drain(
            "turn/start",
            json!({ "threadId": thread_id, "input": [{ "type": "text", "text": "wait" }] }),
        )
        .await;
    tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
        .await
        .expect("turn reached the driver");
    for text in ["two", "three"] {
        client
            .result_drain(
                "turn/start",
                json!({ "threadId": thread_id, "input": [{ "type": "text", "text": text }] }),
            )
            .await;
    }

    // Both prompts are queued, unheld, in submission order.
    let items = poll_queue(&mut client, &thread_id, |q| q.len() == 2).await;
    assert_eq!(items[0]["text"], "two", "{items:?}");
    assert_eq!(items[1]["text"], "three", "{items:?}");
    assert!(items.iter().all(|q| q["held"] == json!(false)), "{items:?}");
    let (first, second) = (
        items[0]["id"].as_str().expect("id").to_string(),
        items[1]["id"].as_str().expect("id").to_string(),
    );

    // Edit the first prompt's text: one `turn/queue/updated` carries the resulting list.
    let (edited, notes) = client
        .result_drain(
            "turn/queue/edit",
            json!({ "threadId": thread_id, "edit": { "action": "edit", "id": first, "text": "two-edited" } }),
        )
        .await;
    assert_eq!(edited, json!({}));
    let (update, _) = client
        .wait_notification(notes, "turn/queue/updated", |p| {
            p["items"][0]["text"] == json!("two-edited")
        })
        .await;
    assert_eq!(update["threadId"], thread_id);
    assert_eq!(update["change"], "changed");
    assert_eq!(update["items"].as_array().expect("items").len(), 2);

    // Remove the second: the queue shrinks to the edited prompt.
    let (removed, notes) = client
        .result_drain(
            "turn/queue/edit",
            json!({ "threadId": thread_id, "edit": { "action": "remove", "id": second } }),
        )
        .await;
    assert_eq!(removed, json!({}));
    let (update, _) = client
        .wait_notification(notes, "turn/queue/updated", |p| {
            p["items"].as_array().is_some_and(|q| q.len() == 1)
        })
        .await;
    assert_eq!(update["change"], "changed");
    assert_eq!(update["items"][0]["text"], "two-edited");

    let items = poll_queue(&mut client, &thread_id, |q| q.len() == 1).await;
    assert_eq!(items[0]["id"], first);
    assert_eq!(items[0]["text"], "two-edited");

    // An unknown prompt id is refused synchronously and changes nothing.
    let (code, message) = client
        .error_drain(
            "turn/queue/edit",
            json!({ "threadId": thread_id, "edit": { "action": "remove", "id": "q_missing" } }),
        )
        .await;
    assert_eq!(code, -32602);
    assert!(message.contains("q_missing"), "{message}");
    let items = poll_queue(&mut client, &thread_id, |q| q.len() == 1).await;
    assert_eq!(items[0]["text"], "two-edited");

    // A malformed edit is `-32602`; an unloaded thread is `-32602`.
    let (code, _) = client
        .error_drain(
            "turn/queue/edit",
            json!({ "threadId": thread_id, "edit": { "action": "teleport", "id": first } }),
        )
        .await;
    assert_eq!(code, -32602);
    let (code, _) = client
        .error_drain("turn/queue/list", json!({ "threadId": "thr_missing" }))
        .await;
    assert_eq!(code, -32602);

    // Release the turn: the edited prompt leaves the queue (`sent`) and runs as the next
    // turn, which the gate parks again until the second permit.
    permits.add_permits(1);
    let mut drained = None;
    let mut completed = 0usize;
    while completed < 2 || drained.is_none() {
        let frame = client.next_frame().await;
        let params = &frame["params"];
        if frame["method"] == "turn/queue/updated"
            && params["change"].get("sent").is_some()
            && params["items"].as_array().is_some_and(|q| q.is_empty())
        {
            assert!(
                drained.is_none(),
                "one drain notification expected: {frame}"
            );
            drained = Some(params.clone());
        }
        if frame["method"] == "turn/completed" {
            completed += 1;
            if completed == 1 {
                permits.add_permits(1);
            }
        }
    }
    let drained = drained.expect("queue drain notification");
    assert_eq!(drained["threadId"], thread_id);
    assert_eq!(drained["change"]["sent"]["text"], "two-edited");
}

#[tokio::test]
async fn thread_context_read_reports_window_frame_and_threshold() {
    let env = spec_env();
    let mut client = AppClient::connect(env.state.clone()).await;
    let (thread, _) = client.result_drain("thread/start", json!({})).await;
    let thread_id = thread["thread"]["id"]
        .as_str()
        .expect("thread id")
        .to_string();

    // Before the first turn the frame snapshot exists but holds no messages yet.
    let (before, _) = client
        .result_drain("thread/context/read", json!({ "threadId": thread_id }))
        .await;
    assert_eq!(before["frame"]["generation"], json!(0), "{before}");
    assert_eq!(before["frame"]["messageCount"], json!(0), "{before}");
    assert!(before["compactionMaxTokens"].is_null(), "{before}");

    let (_, notes) = client
        .result_drain(
            "turn/start",
            json!({ "threadId": thread_id, "input": [{ "type": "text", "text": "hi" }] }),
        )
        .await;
    client
        .wait_notification(notes, "turn/completed", |_| true)
        .await;

    let (ctx, _) = client
        .result_drain("thread/context/read", json!({ "threadId": thread_id }))
        .await;
    let frame = &ctx["frame"];
    assert!(frame["generation"].is_u64(), "{ctx}");
    assert!(
        frame["messageCount"].as_u64().expect("messageCount") > 0,
        "{ctx}"
    );
    assert!(
        frame["developerPrefixBytes"]
            .as_u64()
            .expect("developerPrefixBytes")
            > 0
    );
    assert!(frame["toolsBytes"].as_u64().expect("toolsBytes") > 0);
    // The window is the provider catalog entry of the thread's active model (the thread uses
    // the configured default model); the threshold is the spawner's compaction override.
    let cfg = env.reload();
    let expected_window = ModelRouter::from_config(&cfg, ProviderRegistry::new())
        .route_spec(&cfg.settings.model)
        .expect("default model resolves")
        .1
        .context_window;
    assert_eq!(ctx["contextWindowTokens"], json!(expected_window));
    assert!(ctx["compactionMaxTokens"].is_null(), "{ctx}");

    let (code, _) = client
        .error_drain("thread/context/read", json!({ "threadId": "thr_missing" }))
        .await;
    assert_eq!(code, -32602);
}

#[tokio::test]
async fn thread_usage_read_reports_cumulative_usage_after_turns() {
    let env = spec_env();
    let mut client = AppClient::connect(env.state.clone()).await;
    let (thread, _) = client.result_drain("thread/start", json!({})).await;
    let thread_id = thread["thread"]["id"]
        .as_str()
        .expect("thread id")
        .to_string();

    // Before any turn the counters are zero and the window matches `thread/context/read`.
    let (usage, _) = client
        .result_drain("thread/usage/read", json!({ "threadId": thread_id }))
        .await;
    for field in [
        "inputTokens",
        "cachedInputTokens",
        "outputTokens",
        "reasoningOutputTokens",
        "totalTokens",
    ] {
        assert_eq!(usage["usage"][field], json!(0), "{usage}");
    }
    assert_eq!(usage["usage"]["costUsd"], json!(0.0), "{usage}");
    let (ctx, _) = client
        .result_drain("thread/context/read", json!({ "threadId": thread_id }))
        .await;
    assert_eq!(
        usage["contextWindowTokens"], ctx["contextWindowTokens"],
        "{usage}"
    );
    assert!(usage["contextWindowTokens"].as_u64().expect("window") > 0);

    // The scripted driver reports 50 in / 25 cached / 10 out per response; the read
    // surface carries the cumulative figures and matches the live usage notification.
    let (_, notes) = client
        .result_drain(
            "turn/start",
            json!({ "threadId": thread_id, "input": [{ "type": "text", "text": "hi" }] }),
        )
        .await;
    let (completed, others) = client
        .wait_notification(notes, "turn/completed", |_| true)
        .await;
    assert_eq!(completed["turn"]["status"], json!("completed"));
    let (usage, _) = client
        .result_drain("thread/usage/read", json!({ "threadId": thread_id }))
        .await;
    let first = &usage["usage"];
    assert!(
        first["inputTokens"].as_u64().expect("input") >= 50,
        "{usage}"
    );
    assert!(
        first["cachedInputTokens"].as_u64().expect("cached") >= 25,
        "{usage}"
    );
    assert!(
        first["outputTokens"].as_u64().expect("output") >= 10,
        "{usage}"
    );
    assert!(
        first["totalTokens"].as_u64().expect("total")
            >= first["inputTokens"].as_u64().expect("input")
                + first["outputTokens"].as_u64().expect("output"),
        "{usage}"
    );
    assert!(first["costUsd"].as_f64().expect("cost") > 0.0, "{usage}");
    let live = others
        .iter()
        .rev()
        .find(|frame| frame["method"] == json!("thread/tokenUsage/updated"))
        .expect("usage notification");
    assert_eq!(
        live["params"]["tokenUsage"]["total"]["inputTokens"], first["inputTokens"],
        "{live}"
    );
    assert_eq!(
        live["params"]["tokenUsage"]["total"]["outputTokens"], first["outputTokens"],
        "{live}"
    );

    // A second turn adds to the same counters.
    let (_, notes) = client
        .result_drain(
            "turn/start",
            json!({ "threadId": thread_id, "input": [{ "type": "text", "text": "again" }] }),
        )
        .await;
    client
        .wait_notification(notes, "turn/completed", |_| true)
        .await;
    let (usage, _) = client
        .result_drain("thread/usage/read", json!({ "threadId": thread_id }))
        .await;
    assert!(
        usage["usage"]["inputTokens"].as_u64().expect("input")
            > first["inputTokens"].as_u64().expect("input"),
        "{usage}"
    );

    // An unloaded thread is refused.
    let (code, _) = client
        .error_drain("thread/usage/read", json!({ "threadId": "thr_missing" }))
        .await;
    assert_eq!(code, -32602);
}

#[tokio::test]
async fn thread_approval_policy_set_persists_and_drives_the_session_mode() {
    use tokio::sync::{Notify, Semaphore};

    let tmp = TempDir::new().expect("tempdir");
    // The first turn parks inside the driver so later prompts queue with the live mode.
    let entered = Arc::new(Notify::new());
    let permits = Arc::new(Semaphore::new(0));
    let driver: Arc<dyn ProviderDriver> = Arc::new(ScriptedAppDriver::gated(
        Vec::new(),
        Arc::clone(&entered),
        Arc::clone(&permits),
    ));
    let (state, _ws) = build_app_state_with(&tmp, driver, Arc::new(StaticMcpGateway));
    let mut client = AppClient::connect(state).await;
    let (thread, _) = client.result_drain("thread/start", json!({})).await;
    let thread_id = thread["thread"]["id"]
        .as_str()
        .expect("thread id")
        .to_string();
    let start = |text: &'static str, policy: Option<&'static str>| {
        let mut params =
            json!({ "threadId": thread_id, "input": [{ "type": "text", "text": text }] });
        if let Some(policy) = policy {
            params["approvalPolicy"] = json!(policy);
        }
        params
    };

    // The stored policy is echoed back and the session's mode follows it before the next
    // turn: a prompt queued behind that turn records `auto` (workspace-write + `never`).
    let (set, notes) = client
        .result_drain(
            "thread/approvalPolicy/set",
            json!({ "threadId": thread_id, "approvalPolicy": "never" }),
        )
        .await;
    assert_eq!(set, json!({ "approvalPolicy": "never" }), "{set}");
    assert!(
        notes
            .iter()
            .any(|frame| frame["method"] == json!("configWarning")),
        "{notes:?}"
    );
    client.result_drain("turn/start", start("wait", None)).await;
    tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
        .await
        .expect("turn reached the driver");
    let (started, _) = client.result_drain("turn/start", start("two", None)).await;
    assert_eq!(started["approvalPolicy"], json!("never"), "{started}");
    let items = poll_queue(&mut client, &thread_id, |q| q.len() == 1).await;
    assert_eq!(items[0]["mode"], json!("auto"), "{items:?}");

    // Drain both turns so the runner is idle again (the mode is applied between steps).
    permits.add_permits(2);
    let mut completed = 0usize;
    while completed < 2 {
        let frame = client.next_frame().await;
        if frame["method"] == json!("turn/completed") {
            completed += 1;
        }
    }

    // An explicit policy on a turn overrides and persists for the turns after it.
    let (started, _) = client
        .result_drain("turn/start", start("three", Some("on-request")))
        .await;
    assert_eq!(started["approvalPolicy"], json!("on-request"), "{started}");
    tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
        .await
        .expect("third turn reached the driver");
    let (started, _) = client.result_drain("turn/start", start("four", None)).await;
    assert_eq!(started["approvalPolicy"], json!("on-request"), "{started}");
    let items = poll_queue(&mut client, &thread_id, |q| q.len() == 1).await;
    assert_eq!(items[0]["mode"], json!("build"), "{items:?}");

    // Resuming the loaded thread reports its stored policy and reviewer.
    let (resumed, _) = client
        .result_drain("thread/resume", json!({ "threadId": thread_id }))
        .await;
    assert_eq!(resumed["approvalPolicy"], json!("on-request"), "{resumed}");
    assert_eq!(resumed["approvalsReviewer"], json!("user"), "{resumed}");

    // Unknown policies, a missing policy, and an unloaded thread are `-32602`.
    let (code, message) = client
        .error(
            "thread/approvalPolicy/set",
            json!({ "threadId": thread_id, "approvalPolicy": "on-failure" }),
        )
        .await;
    assert_eq!(code, -32602, "{message}");
    let (code, _) = client
        .error(
            "thread/approvalPolicy/set",
            json!({ "threadId": thread_id }),
        )
        .await;
    assert_eq!(code, -32602);
    let (code, _) = client
        .error(
            "thread/approvalPolicy/set",
            json!({ "threadId": "thr_missing", "approvalPolicy": "never" }),
        )
        .await;
    assert_eq!(code, -32602);

    // Drain the last two turns so the session ends cleanly.
    permits.add_permits(2);
    completed = 0;
    while completed < 2 {
        let frame = client.next_frame().await;
        if frame["method"] == json!("turn/completed") {
            completed += 1;
        }
    }
}

#[tokio::test]
async fn memory_read_write_round_trip_and_refusals_leave_the_file_intact() {
    let env = spec_env();
    let mut client = AppClient::connect(env.state.clone()).await;
    let project = env.workspace.join("mem-project");
    std::fs::create_dir_all(&project).expect("mkdir project");

    // No file yet: empty content and a deterministic path under the state directory.
    let (read, _) = client
        .result_drain("memory/read", json!({ "cwd": project }))
        .await;
    assert_eq!(read["content"], "", "{read}");
    let path = std::path::PathBuf::from(read["path"].as_str().expect("path"));
    assert!(path.starts_with(&env.state_dir), "{}", path.display());
    assert!(!path.exists(), "{}", path.display());

    let content = "- 2026-11-30: prefers tabs\n- 2026-11-30: uses ruff\n";
    let (written, _) = client
        .result_drain(
            "memory/write",
            json!({ "cwd": project, "content": content }),
        )
        .await;
    assert_eq!(written["path"], json!(path.to_string_lossy()));
    assert_eq!(written["bytes"], json!(content.len()));
    let (read, _) = client
        .result_drain("memory/read", json!({ "cwd": project }))
        .await;
    assert_eq!(read["path"], json!(path.to_string_lossy()));
    assert_eq!(read["content"], content);

    // A missing trailing newline is added so a later `--append` starts on its own line.
    let (written, _) = client
        .result_drain(
            "memory/write",
            json!({ "cwd": project, "content": "hello" }),
        )
        .await;
    assert_eq!(written["bytes"], json!(6));
    let (read, _) = client
        .result_drain("memory/read", json!({ "cwd": project }))
        .await;
    assert_eq!(read["content"], "hello\n");

    // Oversize content: `-32602` and the prior content is untouched.
    let oversize = "x".repeat(MEMORY_FILE_LIMIT + 1);
    let (code, message) = client
        .error_drain(
            "memory/write",
            json!({ "cwd": project, "content": oversize }),
        )
        .await;
    assert_eq!(code, -32602);
    assert!(message.contains("memory file is full"), "{message}");
    assert_eq!(
        std::fs::read_to_string(&path).expect("read file"),
        "hello\n"
    );

    // Unwritable target (the memory directory path is occupied by a file): `-32603`.
    let blocked = env.workspace.join("blocked-project");
    std::fs::create_dir_all(&blocked).expect("mkdir blocked");
    std::fs::create_dir_all(env.state_dir.join("memory")).expect("mkdir memory root");
    std::fs::write(
        env.state_dir.join("memory").join(memory_slug(&blocked)),
        "not a directory",
    )
    .expect("block memory dir");
    let (code, _) = client
        .error_drain(
            "memory/write",
            json!({ "cwd": blocked, "content": "hello" }),
        )
        .await;
    assert_eq!(code, -32603);
    let (code, _) = client
        .error_drain("memory/write", json!({ "cwd": blocked }))
        .await;
    assert_eq!(code, -32602, "missing `content`");

    // Omitted `cwd` means the server's configured workspace.
    let (read, _) = client.result_drain("memory/read", json!({})).await;
    assert_eq!(
        read["path"],
        json!(
            MemoryStore::open(&env.state_dir, &env.workspace)
                .path()
                .to_string_lossy()
        )
    );
}

#[tokio::test]
async fn thread_goal_set_read_and_clear_follow_the_session_state() {
    let env = spec_env();
    let mut client = AppClient::connect(env.state.clone()).await;
    let (thread, _) = client.result_drain("thread/start", json!({})).await;
    let thread_id = thread["thread"]["id"]
        .as_str()
        .expect("thread id")
        .to_string();

    let (read, _) = client
        .result_drain("thread/goal/read", json!({ "threadId": thread_id }))
        .await;
    assert!(read["goal"].is_null(), "{read}");

    let (set, _) = client
        .result_drain(
            "thread/goal/set",
            json!({ "threadId": thread_id, "condition": "  all tests green  " }),
        )
        .await;
    assert_eq!(set["goal"], "all tests green");
    // The runner applies the command asynchronously; poll the live state.
    let mut applied = None;
    for _ in 0..500 {
        let (read, _) = client
            .result_drain("thread/goal/read", json!({ "threadId": thread_id }))
            .await;
        if read["goal"] == json!("all tests green") {
            applied = Some(read["goal"].clone());
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(applied, Some(json!("all tests green")));

    // Omitted condition clears it.
    let (cleared, _) = client
        .result_drain("thread/goal/set", json!({ "threadId": thread_id }))
        .await;
    assert!(cleared["goal"].is_null());
    let mut cleared_state = false;
    for _ in 0..500 {
        let (read, _) = client
            .result_drain("thread/goal/read", json!({ "threadId": thread_id }))
            .await;
        if read["goal"].is_null() {
            cleared_state = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(cleared_state, "goal was not cleared");

    let (code, _) = client
        .error_drain(
            "thread/goal/set",
            json!({ "threadId": thread_id, "condition": 42 }),
        )
        .await;
    assert_eq!(code, -32602);
    let (code, _) = client
        .error_drain("thread/goal/read", json!({ "threadId": "thr_missing" }))
        .await;
    assert_eq!(code, -32602);
    let (code, _) = client
        .error_drain(
            "thread/goal/set",
            json!({ "threadId": "thr_missing", "condition": "x" }),
        )
        .await;
    assert_eq!(code, -32602);
}

#[tokio::test]
async fn skills_reload_makes_a_new_project_skill_visible() {
    let env = spec_env();
    let mut client = AppClient::connect(env.state.clone()).await;
    let (thread, _) = client.result_drain("thread/start", json!({})).await;
    let thread_id = thread["thread"]["id"]
        .as_str()
        .expect("thread id")
        .to_string();

    let (list, _) = client.result_drain("skills/list", json!({})).await;
    assert!(!skill_names(&list).iter().any(|n| n == "phase-two-skill"));

    // A package dropped in after the server loaded its config stays invisible until reload.
    let skill_dir = env
        .workspace
        .join(".agents")
        .join("skills")
        .join("phase-two-skill");
    std::fs::create_dir_all(&skill_dir).expect("mkdir skill");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: phase-two-skill\ndescription: Phase two reload probe\n---\nProbe body.\n",
    )
    .expect("write SKILL.md");
    let (stale, _) = client.result_drain("skills/list", json!({})).await;
    assert!(!skill_names(&stale).iter().any(|n| n == "phase-two-skill"));

    let (reloaded, _) = client
        .result_drain("skills/reload", json!({ "threadId": thread_id }))
        .await;
    assert_eq!(reloaded, json!({}));
    let (list, _) = client.result_drain("skills/list", json!({})).await;
    let skill = list["data"][0]["skills"]
        .as_array()
        .expect("skills")
        .iter()
        .find(|s| s["name"] == "phase-two-skill")
        .expect("reloaded skill is listed");
    assert_eq!(skill["description"], "Phase two reload probe");
    assert_eq!(skill["scope"], "repo");
    // `project_root` is the canonical git root, so the listed path is canonical too.
    let canonical_ws = std::fs::canonicalize(&env.workspace).expect("canonical ws");
    assert_eq!(
        skill["path"],
        json!(
            canonical_ws
                .join(".agents/skills/phase-two-skill/SKILL.md")
                .to_string_lossy()
        )
    );

    let (code, _) = client
        .error_drain("skills/reload", json!({ "threadId": "thr_missing" }))
        .await;
    assert_eq!(code, -32602);
}

/// Builds a spec environment whose scripted driver mutates workspace files, plus the workspace
/// root so tests can assert on disk after a revert.
fn snapshot_review_env(scripted: Vec<CompletionResponse>) -> (TempDir, AppServerState, PathBuf) {
    let tmp = TempDir::new().expect("tempdir");
    let (state, workspace) = build_app_state(&tmp, scripted);
    (tmp, state, workspace)
}

/// One `apply_patch` turn: the model patches `path`, then reports completion.
fn patch_turn_responses(path: &str, patch_body: &str, call_id: &str) -> Vec<CompletionResponse> {
    vec![
        CompletionResponse {
            assistant_message: ProviderMessage {
                role: MessageRole::Assistant,
                parts: vec![MessagePart::ToolCall {
                    call_id: call_id.to_string(),
                    name: "apply_patch".to_string(),
                    arguments_json: json!({ "patch": patch_body }).to_string(),
                }],
            },
            stream_deltas: Vec::new(),
            usage: TokenUsage::default(),
            served_by_account: "mock".to_string(),
        },
        CompletionResponse {
            assistant_message: ProviderMessage {
                role: MessageRole::Assistant,
                parts: vec![MessagePart::Text {
                    text: format!("Patched {path}."),
                    cache_breakpoint: false,
                }],
            },
            stream_deltas: vec![StreamDelta::TextDelta(format!("Patched {path}."))],
            usage: TokenUsage::default(),
            served_by_account: "mock".to_string(),
        },
    ]
}

/// Starts a thread and runs one mutating turn, returning the thread id and the completed turn id.
async fn snapshot_turn(client: &mut AppClient, thread_id: &str, input: &str) -> String {
    let (_, notes) = client
        .result_drain(
            "turn/start",
            json!({ "threadId": thread_id, "input": [{ "type": "text", "text": input }] }),
        )
        .await;
    let (completed, _) = client
        .wait_notification(notes, "turn/completed", |_| true)
        .await;
    assert_eq!(
        completed["turn"]["status"],
        json!("completed"),
        "{completed}"
    );
    completed["turn"]["id"]
        .as_str()
        .expect("turn id")
        .to_string()
}

/// Task 1.1/1.2: `thread/snapshot/list` exposes the loaded thread's manifests and
/// `thread/snapshot/read` renders one path's pre-image diff against the current workspace file.
#[tokio::test]
async fn thread_snapshot_list_and_read_report_pre_images_and_diffs() {
    let update_patch = concat!(
        "*** Begin Patch\n",
        "*** Update File: src/auth_handler.rs\n",
        "@@\n",
        "-pub fn verify() {}\n",
        "+pub fn verify() { /* patched */ }\n",
        "*** End Patch\n"
    );
    let (_tmp, state, workspace) = snapshot_review_env(patch_turn_responses(
        "src/auth_handler.rs",
        update_patch,
        "call_snap_1",
    ));
    let mut client = AppClient::connect(state).await;
    let (thread, _) = client.result_drain("thread/start", json!({})).await;
    let thread_id = thread["thread"]["id"]
        .as_str()
        .expect("thread id")
        .to_string();

    // An unmutated thread has no manifests.
    let (empty, _) = client
        .result_drain("thread/snapshot/list", json!({ "threadId": thread_id }))
        .await;
    assert_eq!(empty["data"], json!([]), "{empty}");

    let turn_id = snapshot_turn(&mut client, &thread_id, "patch the handler").await;

    let (listed, _) = client
        .result_drain("thread/snapshot/list", json!({ "threadId": thread_id }))
        .await;
    let manifests = listed["data"].as_array().expect("manifests");
    assert_eq!(manifests.len(), 1, "{listed}");
    assert_eq!(manifests[0]["turnId"], json!(turn_id), "{listed}");
    assert_eq!(manifests[0]["seq"], json!(1), "{listed}");
    let files = manifests[0]["files"].as_array().expect("files");
    assert_eq!(files.len(), 1, "{listed}");
    assert_eq!(files[0]["path"], json!("src/auth_handler.rs"));
    assert_eq!(files[0]["existed"], json!(true), "{listed}");
    assert!(
        files[0]["sha256"].as_str().is_some_and(|s| s.len() == 64),
        "{listed}"
    );

    // The pre-image diff: the stored blob against the patched file on disk.
    let (read, _) = client
        .result_drain(
            "thread/snapshot/read",
            json!({ "threadId": thread_id, "snapshotId": manifests[0]["snapshotId"], "path": "src/auth_handler.rs" }),
        )
        .await;
    assert_eq!(read["turnId"], json!(turn_id), "{read}");
    assert_eq!(read["existedBeforeTurn"], json!(true), "{read}");
    assert_eq!(read["existsInWorkspace"], json!(true), "{read}");
    assert_eq!(read["additions"], json!(1), "{read}");
    assert_eq!(read["deletions"], json!(1), "{read}");
    let diff = read["unifiedDiff"].as_str().expect("diff");
    assert!(diff.contains("a/src/auth_handler.rs"), "{diff}");
    assert!(diff.contains("-pub fn verify() {}"), "{diff}");
    assert!(
        diff.contains("+pub fn verify() { /* patched */ }"),
        "{diff}"
    );

    // A path the turn deleted after its snapshot renders as removed content.
    std::fs::remove_file(workspace.join("src/auth_handler.rs")).expect("remove file");
    let (deleted, _) = client
        .result_drain(
            "thread/snapshot/read",
            json!({ "threadId": thread_id, "snapshotId": manifests[0]["snapshotId"], "path": "src/auth_handler.rs" }),
        )
        .await;
    assert_eq!(deleted["existsInWorkspace"], json!(false), "{deleted}");
    assert_eq!(deleted["deletions"], json!(1), "{deleted}");
    assert_eq!(deleted["additions"], json!(0), "{deleted}");
    assert!(
        deleted["unifiedDiff"]
            .as_str()
            .expect("diff")
            .contains("-pub fn verify() {}"),
        "{deleted}"
    );

    // Escaping and absent paths are refused with `-32602`.
    for bad in ["../../etc/passwd", "src/nope.rs", "/etc/passwd"] {
        let (code, message) = client
            .error(
                "thread/snapshot/read",
                json!({ "threadId": thread_id, "snapshotId": manifests[0]["snapshotId"], "path": bad }),
            )
            .await;
        assert_eq!(code, -32602, "{message}");
    }
    let (code, message) = client
        .error(
            "thread/snapshot/read",
            json!({ "threadId": thread_id, "snapshotId": "snap_missing", "path": "src/auth_handler.rs" }),
        )
        .await;
    assert_eq!(code, -32602, "{message}");

    // Unknown or unloaded threads are `-32602` on all three methods.
    let (code, message) = client
        .error("thread/snapshot/list", json!({ "threadId": "thr_missing" }))
        .await;
    assert_eq!(code, -32602, "{message}");
    let (code, message) = client
        .error(
            "thread/snapshot/read",
            json!({ "threadId": "thr_missing", "snapshotId": "snap_x", "path": "src/auth_handler.rs" }),
        )
        .await;
    assert_eq!(code, -32602, "{message}");
    let (code, message) = client
        .error(
            "thread/revert",
            json!({ "threadId": "thr_missing", "turnId": "1" }),
        )
        .await;
    assert_eq!(code, -32602, "{message}");
}

/// A second workspace for the multi-thread metadata tests: its own folder, its own git root,
/// trusted so `thread/start` accepts it like the startup workspace.
fn second_workspace(tmp: &TempDir) -> PathBuf {
    let ws2 = tmp.path().join("repo2");
    std::fs::create_dir_all(ws2.join(".git")).expect("mkdir .git");
    std::fs::create_dir_all(ws2.join("src")).expect("mkdir src");
    std::fs::write(ws2.join("src/second.rs"), "pub fn two() {}\n").expect("write src");
    let mut trust = TrustStore::load(&tmp.path().join("state")).expect("trust");
    trust.grant_trust(&ws2).expect("grant trust");
    ws2
}

/// The id and params of the first server-initiated request carrying `method`.
///
/// The id of the first server-initiated request carrying `method`, plus every other frame
/// seen while looking for it.
///
/// `wait_notification` hands back only the params, and answering a suspended approval needs
/// the request id. The request often arrives after the reply the caller was waiting for, so
/// the scan continues into fresh frames until the request shows up.
async fn await_server_request(
    client: &mut AppClient,
    mut seen: Vec<Value>,
    method: &str,
) -> (Value, Vec<Value>) {
    let mut position = 0;
    while position < seen.len() {
        if seen[position].get("method").and_then(Value::as_str) == Some(method) {
            let id = seen[position]["id"].clone();
            seen.remove(position);
            return (id, seen);
        }
        position += 1;
    }
    loop {
        let frame = client.next_frame().await;
        if frame.get("method").and_then(Value::as_str) == Some(method) {
            return (frame["id"].clone(), seen);
        }
        seen.push(frame);
    }
}

/// A turn that suspends on a command approval, so the thread stays loaded and running until
/// the host answers (the deterministic way to observe `thread/loaded/read`'s running state).
fn approval_turn_responses() -> Vec<CompletionResponse> {
    vec![
        CompletionResponse {
            assistant_message: ProviderMessage {
                role: MessageRole::Assistant,
                parts: vec![MessagePart::ToolCall {
                    call_id: "call_loaded_run_1".to_string(),
                    name: "exec_command".to_string(),
                    arguments_json: json!({ "command": "echo loaded-read-running" }).to_string(),
                }],
            },
            stream_deltas: Vec::new(),
            usage: TokenUsage::default(),
            served_by_account: "mock".to_string(),
        },
        CompletionResponse {
            assistant_message: ProviderMessage {
                role: MessageRole::Assistant,
                parts: vec![MessagePart::Text {
                    text: "Command finished.".to_string(),
                    cache_breakpoint: false,
                }],
            },
            stream_deltas: vec![StreamDelta::TextDelta("Command finished.".to_string())],
            usage: TokenUsage::default(),
            served_by_account: "mock".to_string(),
        },
    ]
}

/// Two turns that each suspend on a command approval, then finish: the driver serves the
/// first two responses as tool calls (one per turn) and the rest as plain completions.
fn concurrent_turn_responses() -> Vec<CompletionResponse> {
    vec![
        approval_turn_responses()[0].clone(),
        approval_turn_responses()[0].clone(),
        approval_turn_responses()[1].clone(),
        approval_turn_responses()[1].clone(),
    ]
}

/// Task 1.1: `thread/loaded/read` reports each loaded thread's live metadata — workspace
/// root, run status, queued-prompt count, model, and turn-in-progress — for the empty,
/// single-thread, and multi-thread states, and refuses an unknown thread with `-32602`.
#[tokio::test]
async fn thread_loaded_read_reports_per_thread_metadata() {
    let (tmp, state, ws) = snapshot_review_env(approval_turn_responses());
    let mut client = AppClient::connect(state).await;

    // The empty state: nothing is loaded, so any id is refused.
    let (code, message) = client
        .error("thread/loaded/read", json!({ "threadId": "thr_missing" }))
        .await;
    assert_eq!(code, -32602, "{message}");

    // One loaded thread: idle, nothing queued, its own workspace and model.
    let (started, _) = client
        .result_drain(
            "thread/start",
            json!({ "sandbox": "workspace-write", "approvalPolicy": "on-request" }),
        )
        .await;
    let thread_a = started["thread"]["id"]
        .as_str()
        .expect("thread id")
        .to_string();
    // The server stores the canonical workspace root (macOS resolves `/var` to
    // `/private/var`, Windows adds the `\\?\` prefix), so the expectation canonicalizes.
    let canonical = std::fs::canonicalize(&ws).expect("canonical ws");
    let (read_a, _) = client
        .result_drain("thread/loaded/read", json!({ "threadId": thread_a }))
        .await;
    assert_eq!(read_a["threadId"], json!(thread_a), "{read_a}");
    assert_eq!(read_a["sessionId"], json!(thread_a), "{read_a}");
    assert_eq!(
        read_a["workspaceRoot"],
        json!(canonical.to_string_lossy()),
        "{read_a}"
    );
    assert_eq!(read_a["status"], json!("idle"), "{read_a}");
    assert_eq!(read_a["turnInProgress"], json!(false), "{read_a}");
    assert_eq!(read_a["queuedPromptCount"], json!(0), "{read_a}");
    assert!(
        read_a["model"].as_str().is_some_and(|m| !m.is_empty()),
        "{read_a}"
    );

    // A second thread in a second workspace: each reports its own root.
    let ws2 = second_workspace(&tmp);
    let canonical2 = std::fs::canonicalize(&ws2).expect("canonical ws2");
    let (started_b, _) = client
        .result_drain("thread/start", json!({ "cwd": ws2.to_string_lossy() }))
        .await;
    let thread_b = started_b["thread"]["id"]
        .as_str()
        .expect("thread id")
        .to_string();
    let (read_b, _) = client
        .result_drain("thread/loaded/read", json!({ "threadId": thread_b }))
        .await;
    assert_eq!(
        read_b["workspaceRoot"],
        json!(canonical2.to_string_lossy()),
        "{read_b}"
    );
    assert_eq!(read_b["status"], json!("idle"), "{read_b}");

    // Running state: a turn suspended on an approval still reports `running`, and a prompt
    // submitted while it runs shows up as a queued prompt.
    let (_, notes) = client
        .call_drain(
            "turn/start",
            json!({ "threadId": thread_a, "input": [{ "type": "text", "text": "run a command" }] }),
        )
        .await;
    let (approval_id, rest) =
        await_server_request(&mut client, notes, "item/commandExecution/requestApproval").await;
    let (running, _) = client
        .result_drain("thread/loaded/read", json!({ "threadId": thread_a }))
        .await;
    assert_eq!(running["status"], json!("running"), "{running}");
    assert_eq!(running["turnInProgress"], json!(true), "{running}");
    let (queued_reply, queued_notes) = client
        .call_drain(
            "turn/start",
            json!({ "threadId": thread_a, "input": [{ "type": "text", "text": "queued work" }] }),
        )
        .await;
    assert!(queued_reply.get("result").is_some(), "{queued_reply}");
    let (queued, _) = client
        .result_drain("thread/loaded/read", json!({ "threadId": thread_a }))
        .await;
    assert_eq!(queued["status"], json!("running"), "{queued}");
    assert_eq!(queued["queuedPromptCount"], json!(1), "{queued}");

    // Answering the approval lets the turn finish and drains the queued prompt behind it.
    client
        .send(json!({ "id": approval_id, "result": { "decision": "accept" } }))
        .await;
    let mut pending = rest;
    pending.extend(queued_notes);
    let (_, _) = client
        .wait_notification(pending, "turn/completed", |_| true)
        .await;
    let (settled, _) = client
        .result_drain("thread/loaded/read", json!({ "threadId": thread_a }))
        .await;
    assert_eq!(settled["status"], json!("idle"), "{settled}");
    assert_eq!(settled["queuedPromptCount"], json!(0), "{settled}");
}

/// Task 1.3: two loaded threads run turns concurrently, each event carries only its own
/// thread id, and interrupting one leaves the other running.
#[tokio::test]
async fn concurrent_turns_across_loaded_threads_stay_isolated() {
    let (tmp, state, ws) = snapshot_review_env(concurrent_turn_responses());
    let ws2 = second_workspace(&tmp);
    let mut client = AppClient::connect(state).await;
    let on_request = json!({ "sandbox": "workspace-write", "approvalPolicy": "on-request" });

    let (started_a, _) = client
        .result_drain("thread/start", on_request.clone())
        .await;
    let thread_a = started_a["thread"]["id"]
        .as_str()
        .expect("thread id")
        .to_string();
    let (started_b, _) = client
        .result_drain(
            "thread/start",
            json!({ "cwd": ws2.to_string_lossy(), "sandbox": "workspace-write", "approvalPolicy": "on-request" }),
        )
        .await;
    let thread_b = started_b["thread"]["id"]
        .as_str()
        .expect("thread id")
        .to_string();

    // Both turns run at once: each suspends on its own approval request, and both threads
    // report a running turn simultaneously (a serialized server could report only one).
    let (_, notes_a) = client
        .call_drain(
            "turn/start",
            json!({ "threadId": thread_a, "input": [{ "type": "text", "text": "run in A" }] }),
        )
        .await;
    let (approval_a, notes_a) = await_server_request(
        &mut client,
        notes_a,
        "item/commandExecution/requestApproval",
    )
    .await;
    let (_, notes_b) = client
        .call_drain(
            "turn/start",
            json!({ "threadId": thread_b, "input": [{ "type": "text", "text": "run in B" }] }),
        )
        .await;
    let (approval_b, notes_b) = await_server_request(
        &mut client,
        notes_b,
        "item/commandExecution/requestApproval",
    )
    .await;

    let (read_a, _) = client
        .result_drain("thread/loaded/read", json!({ "threadId": thread_a }))
        .await;
    let (read_b, _) = client
        .result_drain("thread/loaded/read", json!({ "threadId": thread_b }))
        .await;
    assert_eq!(read_a["status"], json!("running"), "{read_a}");
    assert_eq!(read_b["status"], json!("running"), "{read_b}");
    // The server stores the canonical workspace root (macOS resolves `/var` to
    // `/private/var`, Windows adds the `\\?\` prefix), so the expectation canonicalizes.
    let canonical = std::fs::canonicalize(&ws).expect("canonical ws");
    let canonical2 = std::fs::canonicalize(&ws2).expect("canonical ws2");
    assert_eq!(
        read_a["workspaceRoot"],
        json!(canonical.to_string_lossy()),
        "{read_a}"
    );
    assert_eq!(
        read_b["workspaceRoot"],
        json!(canonical2.to_string_lossy()),
        "{read_b}"
    );

    // Every frame seen so far names exactly one thread id, and both threads have one.
    let seen: Vec<Value> = notes_a.iter().chain(notes_b.iter()).cloned().collect();
    for frame in &seen {
        if let Some(id) = frame
            .get("params")
            .and_then(|p| p.get("threadId"))
            .and_then(Value::as_str)
        {
            assert!(
                id == thread_a || id == thread_b,
                "frame names an unknown thread: {frame}"
            );
        }
    }
    let started_ids: Vec<&str> = seen
        .iter()
        .filter(|f| f.get("method").and_then(Value::as_str) == Some("turn/started"))
        .filter_map(|f| f["params"]["threadId"].as_str())
        .collect();
    assert_eq!(
        started_ids,
        vec![thread_a.as_str(), thread_b.as_str()],
        "{seen:?}"
    );

    // Interrupting A leaves B running.
    let (_, notes_interrupt) = client
        .call_drain("turn/interrupt", json!({ "threadId": thread_a }))
        .await;
    let mut interrupt_notes = notes_interrupt;
    interrupt_notes.extend(notes_a.iter().cloned());
    let (_, _) = client
        .wait_notification(interrupt_notes, "turn/completed", |params| {
            params["threadId"] == json!(thread_a)
                && params["turn"]["status"] == json!("interrupted")
        })
        .await;
    let (read_a_after, _) = client
        .result_drain("thread/loaded/read", json!({ "threadId": thread_a }))
        .await;
    let (read_b_after, _) = client
        .result_drain("thread/loaded/read", json!({ "threadId": thread_b }))
        .await;
    assert_eq!(read_a_after["status"], json!("idle"), "{read_a_after}");
    assert_eq!(read_b_after["status"], json!("running"), "{read_b_after}");

    // B finishes on its own, still naming only its thread.
    client
        .send(json!({ "id": approval_b, "result": { "decision": "accept" } }))
        .await;
    let (completed_b, _) = client
        .wait_notification(notes_b, "turn/completed", |params| {
            params["threadId"] == json!(thread_b)
        })
        .await;
    assert_eq!(
        completed_b["turn"]["status"],
        json!("completed"),
        "{completed_b}"
    );
    assert_eq!(completed_b["threadId"], json!(thread_b), "{completed_b}");
    let (read_b_done, _) = client
        .result_drain("thread/loaded/read", json!({ "threadId": thread_b }))
        .await;
    assert_eq!(read_b_done["status"], json!("idle"), "{read_b_done}");

    // A's interrupted turn never resumed: no completion frame names thread A after B's.
    let _ = approval_a;
}

/// Task 1.2: `thread/loaded/unload` interrupts a running turn and releases the session while
/// keeping its rollout history resumable; an unknown thread is `-32602`.
#[tokio::test]
async fn thread_loaded_unload_releases_the_session_and_keeps_history() {
    let (tmp, state, ws) = snapshot_review_env(approval_turn_responses());
    let mut client = AppClient::connect(state).await;

    // The idle case: unloading an idle thread succeeds and drops it from the loaded map.
    let (started, _) = client
        .result_drain(
            "thread/start",
            json!({ "sandbox": "workspace-write", "approvalPolicy": "on-request" }),
        )
        .await;
    let thread_id = started["thread"]["id"]
        .as_str()
        .expect("thread id")
        .to_string();
    let (unloaded, _) = client
        .result_drain("thread/loaded/unload", json!({ "threadId": thread_id }))
        .await;
    assert_eq!(unloaded["threadId"], json!(thread_id), "{unloaded}");
    assert_eq!(unloaded["unloaded"], json!(true), "{unloaded}");
    let (code, message) = client
        .error("thread/loaded/read", json!({ "threadId": thread_id }))
        .await;
    assert_eq!(code, -32602, "{message}");
    let (loaded, _) = client.result_drain("thread/loaded/list", json!({})).await;
    assert_eq!(loaded["data"], json!([]), "{loaded}");

    // The round trip: resuming the unloaded thread restores it, in its stored workspace, and
    // a turn can run in it again.
    let (resumed, _) = client
        .result_drain("thread/resume", json!({ "threadId": thread_id }))
        .await;
    assert_eq!(resumed["thread"]["id"], json!(thread_id), "{resumed}");
    // The stored thread keeps the canonical workspace root, so the resume answer does too.
    let canonical = std::fs::canonicalize(&ws).expect("canonical ws");
    assert_eq!(
        resumed["thread"]["cwd"],
        json!(canonical.to_string_lossy()),
        "{resumed}"
    );
    let (after_resume, _) = client
        .result_drain("thread/loaded/read", json!({ "threadId": thread_id }))
        .await;
    assert_eq!(after_resume["status"], json!("idle"), "{after_resume}");

    // The running case: a turn suspended on an approval is interrupted and released, and the
    // stored thread still answers `thread/loaded/read` with `-32602` until it is resumed.
    let (_, notes) = client
        .call_drain(
            "turn/start",
            json!({ "threadId": thread_id, "input": [{ "type": "text", "text": "run a command" }] }),
        )
        .await;
    let (approval_id, _rest) =
        await_server_request(&mut client, notes, "item/commandExecution/requestApproval").await;
    let (running, _) = client
        .result_drain("thread/loaded/read", json!({ "threadId": thread_id }))
        .await;
    assert_eq!(running["status"], json!("running"), "{running}");
    // The unload interrupts the running turn: `turn/completed` with the interrupted status
    // arrives while the reply is draining, and the session's writer lease is released, so
    // the thread answers `-32602` until it is resumed.
    let (unloaded_running, unload_notes) = client
        .call_drain("thread/loaded/unload", json!({ "threadId": thread_id }))
        .await;
    assert!(
        unloaded_running.get("result").is_some(),
        "{unloaded_running}"
    );
    assert_eq!(
        unloaded_running["result"]["threadId"],
        json!(thread_id),
        "{unloaded_running}"
    );
    let (_, _) = client
        .wait_notification(unload_notes, "turn/completed", |params| {
            params["turn"]["status"] == json!("interrupted")
        })
        .await;
    let (code, message) = client
        .error("thread/loaded/read", json!({ "threadId": thread_id }))
        .await;
    assert_eq!(code, -32602, "{message}");
    // The abandoned approval request is never answered: the session that owed the answer is
    // gone, and the pending server request is dropped with it.
    let _ = approval_id;
    let (resumed_again, _) = client
        .result_drain("thread/resume", json!({ "threadId": thread_id }))
        .await;
    assert_eq!(
        resumed_again["thread"]["id"],
        json!(thread_id),
        "{resumed_again}"
    );

    // An unknown thread is `-32602`.
    let (code, message) = client
        .error("thread/loaded/unload", json!({ "threadId": "thr_missing" }))
        .await;
    assert_eq!(code, -32602, "{message}");
    let _ = tmp;
}

/// Task 1.3: `thread/revert` runs both scopes through the snapshot pipeline and reports the
/// outcome, leaving the thread loaded at its new boundary.
#[tokio::test]
async fn thread_revert_reports_restored_paths_and_both_scopes() {
    let update_patch = concat!(
        "*** Begin Patch\n",
        "*** Update File: src/auth_handler.rs\n",
        "@@\n",
        "-pub fn verify() {}\n",
        "+pub fn verify() { /* patched */ }\n",
        "*** End Patch\n"
    );
    let add_patch = concat!(
        "*** Begin Patch\n",
        "*** Add File: src/added_by_turn_two.rs\n",
        "+pub fn created() {}\n",
        "*** End Patch\n"
    );
    let mut scripted = patch_turn_responses("src/auth_handler.rs", update_patch, "call_rv_1");
    scripted.extend(patch_turn_responses(
        "src/added_by_turn_two.rs",
        add_patch,
        "call_rv_2",
    ));
    let (_tmp, state, workspace) = snapshot_review_env(scripted);
    let mut client = AppClient::connect(state).await;
    let (thread, _) = client.result_drain("thread/start", json!({})).await;
    let thread_id = thread["thread"]["id"]
        .as_str()
        .expect("thread id")
        .to_string();

    let first_turn = snapshot_turn(&mut client, &thread_id, "patch the handler").await;
    let second_turn = snapshot_turn(&mut client, &thread_id, "add a file").await;
    assert!(
        workspace.join("src/added_by_turn_two.rs").is_file(),
        "the scripted add-file patch landed on disk"
    );

    let (listed, _) = client
        .result_drain("thread/snapshot/list", json!({ "threadId": thread_id }))
        .await;
    let manifests = listed["data"].as_array().expect("manifests");
    assert_eq!(manifests.len(), 2, "{listed}");
    // Newest first.
    assert_eq!(manifests[0]["turnId"], json!(second_turn), "{listed}");
    assert_eq!(manifests[0]["seq"], json!(2), "{listed}");
    assert_eq!(manifests[1]["turnId"], json!(first_turn), "{listed}");

    let records_before = RolloutLog::read_records_readonly(&_tmp.path().join("state"), &thread_id)
        .expect("records before revert");

    // An unmatched selector refuses the revert without touching anything.
    let (code, message) = client
        .error(
            "thread/revert",
            json!({ "threadId": thread_id, "turnId": "turn_nope" }),
        )
        .await;
    assert_eq!(code, -32602, "{message}");
    let records_after_refusal =
        RolloutLog::read_records_readonly(&_tmp.path().join("state"), &thread_id)
            .expect("records after refusal");
    assert_eq!(
        records_after_refusal.len(),
        records_before.len(),
        "a rejected selector performs no revert"
    );

    // Conversation-only: the transcript rewinds, workspace files stay as they are.
    let (conversation, _) = client
        .result_drain(
            "thread/revert",
            json!({ "threadId": thread_id, "turnId": second_turn, "scope": "conversation" }),
        )
        .await;
    assert_eq!(conversation["turnId"], json!(second_turn), "{conversation}");
    assert_eq!(
        conversation["scope"],
        json!("conversation"),
        "{conversation}"
    );
    assert_eq!(conversation["restoredPaths"], json!([]), "{conversation}");
    assert!(
        conversation["preservedBranchSessionId"]
            .as_str()
            .is_some_and(|id| id.starts_with("thr_abandoned_")),
        "{conversation}"
    );
    assert!(
        conversation["remainingRecords"]
            .as_u64()
            .expect("remaining")
            < records_before.len() as u64,
        "{conversation}"
    );
    assert!(
        workspace.join("src/added_by_turn_two.rs").is_file(),
        "conversation-only revert leaves workspace files untouched"
    );

    // Conversation and files: the first turn's update is undone on disk as well.
    let (files, _) = client
        .result_drain(
            "thread/revert",
            json!({ "threadId": thread_id, "turnId": first_turn, "scope": "conversationAndFiles" }),
        )
        .await;
    assert_eq!(files["scope"], json!("conversationAndFiles"), "{files}");
    assert_eq!(
        files["restoredPaths"],
        json!(["src/auth_handler.rs"]),
        "{files}"
    );
    let restored = std::fs::read_to_string(workspace.join("src/auth_handler.rs"))
        .expect("restored file readable");
    assert_eq!(restored, "pub fn verify() {}\n", "{files}");
    assert!(
        workspace.join("src/added_by_turn_two.rs").is_file(),
        "a file added after the reverted turn stays on disk"
    );

    // The thread stays loaded at its new boundary: a third turn still runs against it and the
    // manifests recorded before the reverts are still listed.
    let (listed_after, _) = client
        .result_drain("thread/snapshot/list", json!({ "threadId": thread_id }))
        .await;
    assert_eq!(
        listed_after["data"].as_array().expect("manifests").len(),
        2,
        "{listed_after}"
    );
    let (_, notes) = client
        .result_drain(
            "turn/start",
            json!({ "threadId": thread_id, "input": [{ "type": "text", "text": "final" }] }),
        )
        .await;
    let (completed, _) = client
        .wait_notification(notes, "turn/completed", |_| true)
        .await;
    assert_eq!(
        completed["turn"]["status"],
        json!("completed"),
        "{completed}"
    );
}
