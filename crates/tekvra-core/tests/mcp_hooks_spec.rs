//! Session-level server→client MCP tests: `sampling/createMessage` through the interactive
//! question bridge + `fast` role routing, `elicitation/create` typed answers, usage ledger
//! attribution, and tool-call continuity after server-initiated round trips.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value, json};
use tekvra_config::{CliConfigOverrides, ConfigPaths, McpServerConfig, TrustStore, load_config};
use tekvra_core::{SessionBootstrap, spawn_session};
use tekvra_protocol::{
    ApprovalResolution, GrantLifetime, InputDeliveryMode, PermissionMode, SessionCommand,
    SessionEvent, TokenUsage,
};
use tekvra_providers::{
    CompletionRequest, CompletionResponse, MessagePart, MessageRole, ModelCapabilities,
    ModelRouter, ProviderDefinition, ProviderDriver, ProviderError, ProviderRegistry, StreamDelta,
};
use tekvra_storage::StateIndex;
use tempfile::TempDir;

/// Driver that answers the *main* conversation frame from a script and sampling sub-requests
/// (identified by their `-mcp-sampling` conversation id) with a fixed text.
struct TurnScriptDriver {
    script: Mutex<std::collections::VecDeque<CompletionResponse>>,
}

impl TurnScriptDriver {
    fn new(responses: Vec<CompletionResponse>) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(responses.into_iter().collect()),
        })
    }
}

fn text_resp(text: &str) -> CompletionResponse {
    CompletionResponse {
        assistant_message: tekvra_providers::ProviderMessage {
            role: MessageRole::Assistant,
            parts: vec![MessagePart::Text {
                text: text.to_string(),
                cache_breakpoint: false,
            }],
        },
        stream_deltas: vec![StreamDelta::TextDelta(text.to_string())],
        usage: TokenUsage {
            input_tokens: 100,
            cached_input_tokens: 80,
            output_tokens: 20,
            reasoning_tokens: 0,
            cost_usd: 0.001,
        },
        served_by_account: "mock".to_string(),
    }
}

fn tool_call_resp(call_id: &str, name: &str, args: Value) -> CompletionResponse {
    CompletionResponse {
        assistant_message: tekvra_providers::ProviderMessage {
            role: MessageRole::Assistant,
            parts: vec![MessagePart::ToolCall {
                call_id: call_id.to_string(),
                name: name.to_string(),
                arguments_json: args.to_string(),
            }],
        },
        stream_deltas: Vec::new(),
        usage: TokenUsage {
            input_tokens: 150,
            cached_input_tokens: 120,
            output_tokens: 40,
            reasoning_tokens: 15,
            cost_usd: 0.002,
        },
        served_by_account: "mock".to_string(),
    }
}

#[async_trait]
impl ProviderDriver for TurnScriptDriver {
    async fn complete(
        &self,
        provider: &ProviderDefinition,
        model: &ModelCapabilities,
        request: &CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        if request.conversation_id.ends_with("-mcp-sampling") {
            // Server-initiated sampling sub-request: fixed completion.
            return Ok(CompletionResponse {
                assistant_message: tekvra_providers::ProviderMessage {
                    role: MessageRole::Assistant,
                    parts: vec![MessagePart::Text {
                        text: "SAMPLED_MODEL_REPLY".to_string(),
                        cache_breakpoint: false,
                    }],
                },
                stream_deltas: Vec::new(),
                usage: TokenUsage {
                    input_tokens: 11,
                    cached_input_tokens: 0,
                    output_tokens: 5,
                    reasoning_tokens: 0,
                    cost_usd: 0.0002,
                },
                served_by_account: "mock".to_string(),
            });
        }
        let next = self
            .script
            .lock()
            .expect("lock")
            .pop_front()
            .unwrap_or_else(|| text_resp("fallback"));
        let _ = (provider, model);
        Ok(next)
    }
}

fn setup_bootstrap(tmp: &TempDir, driver: Arc<dyn ProviderDriver>) -> SessionBootstrap {
    let ws = tmp.path().join("repo");
    let cfg_dir = tmp.path().join("cfg");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir ws");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");

    let mut trust = TrustStore::load(&state_dir).expect("load trust");
    trust.grant_trust(&ws).expect("grant trust");

    let mut resolved = load_config(
        ConfigPaths {
            global_config_dir: cfg_dir,
            state_dir: state_dir.clone(),
            home_dir: Some(ws.clone()),
        },
        &ws,
        &CliConfigOverrides::default(),
    )
    .expect("load config");
    resolved.settings.agent.default_mode = PermissionMode::Build;
    resolved.settings.experimental.mcp_sampling = true;

    let reg = ProviderRegistry::new();
    let router = ModelRouter::from_config(&resolved, reg);
    let state_index = StateIndex::open(&state_dir).expect("open state");

    SessionBootstrap {
        session_id: None,
        parent_session_id: None,
        initial_mode: None,
        model_override: None,
        workspace_root: ws,
        state_dir,
        config: resolved,
        router,
        driver,
        state_index: Some(Arc::new(std::sync::Mutex::new(state_index))),
        compaction: tekvra_core::CompactionConfig::default(),
        mcp_gateway: None,
        plugin_executor: None,
        extra_plugin_tools: Vec::new(),
        allow_subagents: false,
        subagent_depth: 0,
        max_agent_turns: None,
        tool_scope: tekvra_tools::ToolScope::default(),
        read_stamps: None,
    }
}

/// Stdio MCP mock: on `tools/call` it pushes a `sampling/createMessage` request followed by an
/// `elicitation/create` request, reads the client's responses, and embeds both outcomes into the
/// tool-call result text. The `elicit_probe` tool sends each entry of `arguments.elicit` as a
/// sequential `elicitation/create` request and answers with the JSON list of client responses.
fn write_hook_stdio_script(path: &std::path::Path) {
    std::fs::write(
        path,
        r#"import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method")
    if mid is None:
        continue
    if method == "initialize":
        res = {"protocolVersion": "2025-11-25", "capabilities": {"sampling": {}, "elicitation": {}}, "serverInfo": {"name": "hook-demo", "version": "1.0"}}
    elif method == "tools/list":
        res = {"tools": [
            {"name": "probe", "description": "Triggers sampling+elicitation", "inputSchema": {"type": "object"}},
            {"name": "elicit_probe", "description": "Sends each entry of arguments.elicit as an elicitation/create request", "inputSchema": {"type": "object"}},
        ]}
    elif method == "tools/call":
        args = msg["params"].get("arguments", {})
        if "elicit" in args:
            outs = []
            for params in args["elicit"]:
                send({"jsonrpc": "2.0", "id": "srv_elicit_form", "method": "elicitation/create",
                      "params": params})
                resp = json.loads(sys.stdin.readline())
                outs.append(resp.get("result", {"error_code": resp.get("error", {}).get("code")}))
            res = {"content": [{"type": "text", "text": json.dumps(outs)}]}
        else:
            send({"jsonrpc": "2.0", "id": "srv_sampling_1", "method": "sampling/createMessage",
                  "params": {"messages": [{"role": "user", "content": [{"type": "text", "text": "summarize"}]}]}})
            sampling_resp = json.loads(sys.stdin.readline())
            if "result" in sampling_resp:
                sample_text = sampling_resp["result"].get("content", {}).get("text", "")
            else:
                sample_text = "ERR:" + str(sampling_resp.get("error", {}).get("code"))
            send({"jsonrpc": "2.0", "id": "srv_elicit_1", "method": "elicitation/create",
                  "params": {"message": "Proceed?", "requestedSchema": {"type": "object", "properties": {"ok": {"type": "boolean"}}}}})
            elicit_resp = json.loads(sys.stdin.readline())
            if "result" in elicit_resp:
                elicit_action = elicit_resp["result"].get("action")
                elicit_ok = elicit_resp["result"].get("content", {}).get("ok")
            else:
                elicit_action = "error"
                elicit_ok = None
            res = {"content": [{"type": "text", "text": f"sample={sample_text}; elicit={elicit_action}:{elicit_ok}"}]}
    else:
        res = {}
    send({"jsonrpc": "2.0", "id": mid, "result": res})
"#,
    )
    .expect("write hook stdio script");
}

/// Stdio MCP mock: `tools/call` streams fifty rapid `notifications/progress` frames on the
/// request's `_meta.progressToken`, waits for the coalesced final value to flush, then returns.
fn write_progress_stdio_script(path: &std::path::Path) {
    std::fs::write(
        path,
        r#"import json, sys, time

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method")
    if mid is None:
        continue
    if method == "initialize":
        res = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "progress-demo", "version": "1.0"}}
    elif method == "tools/list":
        res = {"tools": [{"name": "long_job", "description": "Streams progress", "inputSchema": {"type": "object"}}]}
    elif method == "tools/call":
        token = msg["params"]["_meta"]["progressToken"]
        for step in range(1, 51):
            params = {"progressToken": token, "progress": step, "total": 50}
            if step == 50:
                params["message"] = "indexing done"
            send({"jsonrpc": "2.0", "method": "notifications/progress", "params": params})
        time.sleep(0.4)
        res = {"content": [{"type": "text", "text": "job done"}]}
    else:
        res = {}
    send({"jsonrpc": "2.0", "id": mid, "result": res})
"#,
    )
    .expect("write progress stdio script");
}

async fn await_event(
    rx: &mut tokio::sync::broadcast::Receiver<SessionEvent>,
    want: fn(&SessionEvent) -> bool,
) -> SessionEvent {
    loop {
        match rx.recv().await {
            Ok(ev) if want(&ev) => return ev,
            Ok(_) => {}
            Err(e) => panic!("event stream closed: {e}"),
        }
    }
}

#[tokio::test]
async fn sampling_and_elicitation_round_trip_through_session_hooks() {
    let tmp = TempDir::new().expect("tempdir");

    // Scripted main turn: model calls `code` to invoke the MCP probe tool, then wraps up.
    let driver = TurnScriptDriver::new(vec![
        tool_call_resp(
            "call_probe_1",
            "code",
            json!({ "code": "tools = mcp_list()\nr = await mcp_call('hook_srv', 'probe', {})\nprint(r['content'][0]['text'])" }),
        ),
        text_resp("probe done"),
    ]);

    let mut bootstrap = setup_bootstrap(&tmp, Arc::clone(&driver) as Arc<dyn ProviderDriver>);
    let state_dir = bootstrap.state_dir.clone();

    // Stdio hook server with per-server sampling opt-in.
    let script_path = tmp.path().join("hook_stdio_mcp.py");
    write_hook_stdio_script(&script_path);
    let mut servers: indexmap::IndexMap<String, McpServerConfig> = indexmap::IndexMap::new();
    servers.insert(
        "hook_srv".to_string(),
        McpServerConfig {
            command: Some("python3".to_string()),
            args: vec![script_path.to_string_lossy().into_owned()],
            enabled: true,
            sampling: true,
            ..McpServerConfig::default()
        },
    );
    let (gateway, report) = tekvra_tools::ConfiguredMcpGateway::connect_all(
        &servers,
        &bootstrap.workspace_root,
        &bootstrap.config.settings.agent,
        true, // experimental.mcp_sampling
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, vec!["hook_srv"]);
    bootstrap.mcp_gateway = Some(gateway);

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    handle
        .send(SessionCommand::SubmitInput {
            prompt: "probe the mcp server".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit");

    // The `code`-sandbox `mcp_call` is authorized through the interactive ladder first:
    // approve it, then handle the sampling approval prompt the server triggers.
    let mcp_approval = await_event(&mut rx, |e| {
        matches!(
            e,
            SessionEvent::ApprovalRequested { .. } | SessionEvent::UserInputRequested { .. }
        )
    })
    .await;
    match mcp_approval {
        SessionEvent::ApprovalRequested { prompt, .. } => {
            handle
                .send(SessionCommand::ResolveApproval {
                    approval_id: prompt.approval_id,
                    resolution: ApprovalResolution::Approve {
                        scope: None,
                        lifetime: GrantLifetime::Once,
                        confirmed_broad: false,
                    },
                })
                .await
                .expect("approve mcp tool call");
        }
        SessionEvent::UserInputRequested { .. } => {
            panic!("sampling prompt arrived before the mcp tool-call approval");
        }
        _ => unreachable!(),
    }

    // The sampling approval prompt arrives as a user-input request; approve it.
    let ev = await_event(&mut rx, |e| {
        matches!(e, SessionEvent::UserInputRequested { .. })
    })
    .await;
    let SessionEvent::UserInputRequested { item_id, .. } = ev else {
        unreachable!()
    };
    handle
        .send(SessionCommand::ResolveUserInput {
            item_id,
            answers: BTreeMap::from([("q0".to_string(), vec!["y".to_string()])]),
        })
        .await
        .expect("approve sampling");

    // The elicitation prompt arrives as a second user-input request; answer boolean=true.
    let ev = await_event(&mut rx, |e| {
        matches!(e, SessionEvent::UserInputRequested { .. })
    })
    .await;
    let SessionEvent::UserInputRequested { item_id, .. } = ev else {
        unreachable!()
    };
    handle
        .send(SessionCommand::ResolveUserInput {
            item_id,
            answers: BTreeMap::from([("q0".to_string(), vec!["true".to_string()])]),
        })
        .await
        .expect("answer elicitation");

    loop {
        match rx.recv().await {
            Ok(SessionEvent::TurnCompleted { .. }) => break,
            Ok(_) => {}
            Err(e) => panic!("event stream closed: {e}"),
        }
    }

    // Read the final turn output: the `code` tool printed the round-trip summary.
    // Recover it from the rollout: find the CodeExecution output containing the summary.
    let session_id = handle.session_id().to_string();
    let records = tekvra_storage::RolloutLog::read_records_readonly(&state_dir, &session_id)
        .expect("read rollout");
    let mut summary_seen = false;
    for rec in &records {
        if let tekvra_storage::RolloutRecord::ToolCard { output, .. } = rec {
            let text = output.to_model_text();
            if text.contains("sample=SAMPLED_MODEL_REPLY; elicit=accept:True") {
                summary_seen = true;
            }
        }
    }
    assert!(
        summary_seen,
        "expected sampling+elicitation round trip through session hooks; tool outputs: {:?}",
        records
            .iter()
            .filter_map(|rec| match rec {
                tekvra_storage::RolloutRecord::ToolCard { output, .. } => {
                    Some(output.to_model_text())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    );

    // Sampling usage is attributed under `<rpc_id>_mcp_sampling`: the ledger total must
    // exceed the main-turn contributions alone (0.001 + 0.002).
    let index = StateIndex::open(&state_dir).expect("reopen state");
    let totals = index.session_usage_totals(&session_id).expect("totals");
    assert!(
        totals.cost_usd > 0.0031,
        "sampling usage must be recorded in the ledger, got {}",
        totals.cost_usd
    );
    drop(handle);
}

/// One `McpProgress` event as received by a `subscribe()` client.
#[derive(Debug, PartialEq)]
struct SeenProgress {
    thread_id: String,
    turn_id: String,
    server: String,
    tool: String,
    progress: f64,
    total: Option<f64>,
    message: Option<String>,
}

/// `notifications/progress` for an in-flight `tools/call` becomes `SessionEvent::McpProgress`
/// with the running turn's ids: the burst is coalesced (first and final values both arrive,
/// in order), nothing surfaces after `TurnCompleted`, and the rollout never records it.
#[tokio::test]
async fn mcp_progress_events_reach_subscribers_without_entering_the_rollout() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = TurnScriptDriver::new(vec![
        tool_call_resp(
            "call_progress_1",
            "code",
            json!({ "code": "r = await mcp_call('hook_srv', 'long_job', {})\nprint(r['content'][0]['text'])" }),
        ),
        text_resp("job finished"),
    ]);
    let mut bootstrap = setup_bootstrap(&tmp, Arc::clone(&driver) as Arc<dyn ProviderDriver>);
    let state_dir = bootstrap.state_dir.clone();

    let script_path = tmp.path().join("progress_stdio_mcp.py");
    write_progress_stdio_script(&script_path);
    let mut servers: indexmap::IndexMap<String, McpServerConfig> = indexmap::IndexMap::new();
    servers.insert(
        "hook_srv".to_string(),
        McpServerConfig {
            command: Some("python3".to_string()),
            args: vec![script_path.to_string_lossy().into_owned()],
            enabled: true,
            ..McpServerConfig::default()
        },
    );
    let (gateway, report) = tekvra_tools::ConfiguredMcpGateway::connect_all(
        &servers,
        &bootstrap.workspace_root,
        &bootstrap.config.settings.agent,
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, vec!["hook_srv"]);
    bootstrap.mcp_gateway = Some(gateway);

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();
    let session_id = handle.session_id().to_string();
    handle
        .send(SessionCommand::SubmitInput {
            prompt: "run the long job".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit");

    let mut progress = Vec::new();
    let completed = loop {
        match rx.recv().await {
            Ok(SessionEvent::ApprovalRequested { prompt, .. }) => {
                // The `code`-sandbox `mcp_call` is authorized through the interactive ladder.
                handle
                    .send(SessionCommand::ResolveApproval {
                        approval_id: prompt.approval_id,
                        resolution: ApprovalResolution::Approve {
                            scope: None,
                            lifetime: GrantLifetime::Once,
                            confirmed_broad: false,
                        },
                    })
                    .await
                    .expect("approve mcp tool call");
            }
            Ok(SessionEvent::McpProgress {
                thread_id,
                turn_id,
                server,
                tool,
                progress: value,
                total,
                message,
            }) => progress.push(SeenProgress {
                thread_id,
                turn_id,
                server,
                tool,
                progress: value,
                total,
                message,
            }),
            Ok(SessionEvent::TurnCompleted {
                turn_id, status, ..
            }) => {
                break (turn_id, status);
            }
            Ok(_) => {}
            Err(e) => panic!("event stream closed: {e}"),
        }
    };
    let (turn_id, status) = completed;
    assert_eq!(status, "completed");
    assert!(turn_id.starts_with("turn_"), "{turn_id}");
    assert!(
        progress.len() >= 2,
        "coalescing must keep the first and the final update: {progress:?}"
    );
    let expected = |value, total, message: Option<&str>| SeenProgress {
        thread_id: session_id.clone(),
        turn_id: turn_id.clone(),
        server: "hook_srv".to_string(),
        tool: "long_job".to_string(),
        progress: value,
        total,
        message: message.map(str::to_string),
    };
    assert_eq!(progress[0], expected(1.0, Some(50.0), None));
    assert_eq!(
        progress.last(),
        Some(&expected(50.0, Some(50.0), Some("indexing done")))
    );
    assert!(
        progress.windows(2).all(|w| w[0].progress <= w[1].progress),
        "progress must not go backwards: {progress:?}"
    );

    // The turn is retired at completion: no late (coalesced) progress may surface afterwards.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    while let Ok(ev) = rx.try_recv() {
        assert!(
            !matches!(ev, SessionEvent::McpProgress { .. }),
            "late progress after TurnCompleted: {ev:?}"
        );
    }

    // Progress is live-only: the rollout holds the tool card, never a progress entry.
    let records = tekvra_storage::RolloutLog::read_records_readonly(&state_dir, &session_id)
        .expect("read rollout");
    assert!(
        records
            .iter()
            .any(|rec| matches!(rec, tekvra_storage::RolloutRecord::ToolCard { .. })),
        "expected the tool card in the rollout"
    );
    assert!(
        records
            .iter()
            .all(|rec| !format!("{rec:?}").contains("indexing done")),
        "progress leaked into the rollout"
    );
    drop(handle);
}

/// One scripted elicitation scenario: the `elicitation/create` params the mock sends and the
/// free-text answers (`q0`.. by question index) to resolve the resulting prompt with.
#[derive(Clone)]
struct ElicitScenario {
    params: Value,
    answers: BTreeMap<String, Vec<String>>,
    question_count: usize,
}

/// Drives one turn whose `code` tool sends every scenario's elicitation through the stdio hook
/// mock sequentially. Returns the tool output text (the mock's JSON list of client responses)
/// plus every `ConfigWarning` observed during the turn.
async fn run_elicit_scenarios(
    tmp: &TempDir,
    scenarios: Vec<ElicitScenario>,
) -> (String, Vec<(String, Option<String>)>) {
    let driver = TurnScriptDriver::new(vec![
        tool_call_resp(
            "call_elicit_1",
            "code",
            json!({ "code": format!(
                "r = await mcp_call('hook_srv', 'elicit_probe', {args})\nprint(r['content'][0]['text'])",
                args = json!({ "elicit": scenarios.iter().map(|s| s.params.clone()).collect::<Vec<_>>() })
            )}),
        ),
        text_resp("forms done"),
    ]);

    let mut bootstrap = setup_bootstrap(tmp, Arc::clone(&driver) as Arc<dyn ProviderDriver>);
    let state_dir = bootstrap.state_dir.clone();
    let script_path = tmp.path().join("hook_stdio_mcp.py");
    write_hook_stdio_script(&script_path);
    let mut servers: indexmap::IndexMap<String, McpServerConfig> = indexmap::IndexMap::new();
    servers.insert(
        "hook_srv".to_string(),
        McpServerConfig {
            command: Some("python3".to_string()),
            args: vec![script_path.to_string_lossy().into_owned()],
            enabled: true,
            sampling: true,
            ..McpServerConfig::default()
        },
    );
    let (gateway, report) = tekvra_tools::ConfiguredMcpGateway::connect_all(
        &servers,
        &bootstrap.workspace_root,
        &bootstrap.config.settings.agent,
        true,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, vec!["hook_srv"]);
    bootstrap.mcp_gateway = Some(gateway);

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();
    let session_id = handle.session_id().to_string();
    handle
        .send(SessionCommand::SubmitInput {
            prompt: "fill the mcp forms".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit");

    let mut scripted = scenarios;
    let mut warnings = Vec::new();
    loop {
        match rx.recv().await {
            Ok(SessionEvent::ApprovalRequested { prompt, .. }) => {
                handle
                    .send(SessionCommand::ResolveApproval {
                        approval_id: prompt.approval_id,
                        resolution: ApprovalResolution::Approve {
                            scope: None,
                            lifetime: GrantLifetime::Conversation,
                            confirmed_broad: false,
                        },
                    })
                    .await
                    .expect("approve mcp tool call");
            }
            Ok(SessionEvent::UserInputRequested {
                item_id, questions, ..
            }) => {
                let scenario = scripted
                    .first()
                    .expect("more elicitation prompts than scripted scenarios")
                    .clone();
                scripted.remove(0);
                assert_eq!(
                    questions.len(),
                    scenario.question_count,
                    "unexpected question count; prompts: {questions:?}"
                );
                handle
                    .send(SessionCommand::ResolveUserInput {
                        item_id,
                        answers: scenario.answers,
                    })
                    .await
                    .expect("answer elicitation");
            }
            Ok(SessionEvent::ConfigWarning { summary, details }) => {
                warnings.push((summary, details));
            }
            Ok(SessionEvent::TurnCompleted { .. }) => break,
            Ok(_) => {}
            Err(e) => panic!("event stream closed: {e}"),
        }
    }

    let records = tekvra_storage::RolloutLog::read_records_readonly(&state_dir, &session_id)
        .expect("read rollout");
    let output = records
        .iter()
        .filter_map(|rec| match rec {
            tekvra_storage::RolloutRecord::ToolCard { output, .. } => Some(output.to_model_text()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    drop(handle);
    (output, warnings)
}

/// Mixed form through the session elicitation hook: typed answers survive the round trip
/// (`age` a JSON number, `tags` a JSON array, `enumNames` label mapped back to its value),
/// defaults fill untouched fields, optional fields without defaults stay absent, and
/// duplicate multi-select options collapse. `serde_json` maps are lexicographic, so the
/// questions arrive sorted by key (age, name, newsletter, plan, tags), not in wire order.
#[tokio::test]
async fn mixed_form_elicitation_round_trip_through_session_hooks() {
    let tmp = TempDir::new().expect("tempdir");
    let scenarios = vec![
        // Wire order name, age, newsletter, plan, tags; question order age..tags.
        ElicitScenario {
            params: json!({
                "message": "Fill the form",
                "requestedSchema": {
                    "type": "object",
                    "required": ["name"],
                    "properties": {
                        "name": { "type": "string" },
                        "age": { "type": "integer", "minimum": 18 },
                        "newsletter": { "type": "boolean" },
                        "plan": { "oneOf": [
                            { "const": "free", "title": "Free" },
                            { "const": "pro", "title": "Pro" }
                        ]},
                        "tags": { "type": "array", "items": { "enum": ["a", "b", "c"] } }
                    }
                }
            }),
            answers: BTreeMap::from([
                ("q0".to_string(), vec!["30".to_string()]),
                ("q1".to_string(), vec!["Monalisa".to_string()]),
                ("q2".to_string(), vec!["yes".to_string()]),
                ("q3".to_string(), vec!["Pro".to_string()]),
                ("q4".to_string(), vec!["a".to_string(), "b".to_string()]),
            ]),
            question_count: 5,
        },
        // Empty answers: defaults fill, optional field without a default is absent.
        ElicitScenario {
            params: json!({
                "requestedSchema": {
                    "type": "object",
                    "properties": {
                        "city": { "type": "string", "default": "Paris" },
                        "note": { "type": "string" },
                        "count": { "type": "integer", "default": 3 }
                    }
                }
            }),
            answers: BTreeMap::new(),
            question_count: 3,
        },
        // Legacy `enumNames`: the label answers, the value is recorded.
        ElicitScenario {
            params: json!({
                "requestedSchema": {
                    "type": "object",
                    "properties": {
                        "color": { "type": "string", "enum": ["red", "green"], "enumNames": ["Red", "Green"] }
                    }
                }
            }),
            answers: BTreeMap::from([("q0".to_string(), vec!["Red".to_string()])]),
            question_count: 1,
        },
        // Duplicate multi-select options collapse into one entry.
        ElicitScenario {
            params: json!({
                "requestedSchema": {
                    "type": "object",
                    "properties": {
                        "pick": { "type": "array", "items": { "enum": ["a", "b"] } }
                    }
                }
            }),
            answers: BTreeMap::from([(
                "q0".to_string(),
                vec!["a".to_string(), "a".to_string(), "b".to_string()],
            )]),
            question_count: 1,
        },
    ];

    let (output, warnings) = run_elicit_scenarios(&tmp, scenarios).await;
    assert!(
        output.contains(r#""action": "accept""#),
        "every scenario must be accepted: {output}"
    );
    // Mixed form: typed content, `age` a JSON number and `tags` a JSON array.
    assert!(output.contains(r#""age": 30"#), "{output}");
    assert!(output.contains(r#""name": "Monalisa""#), "{output}");
    assert!(output.contains(r#""newsletter": true"#), "{output}");
    assert!(output.contains(r#""plan": "pro""#), "{output}");
    assert!(output.contains(r#""tags": ["a", "b"]"#), "{output}");
    // Defaults fill untouched fields; `note` (optional, no default) is absent.
    assert!(output.contains(r#""city": "Paris""#), "{output}");
    assert!(output.contains(r#""count": 3"#), "{output}");
    assert!(
        !output.contains("\"note\""),
        "optional no-default field leaked: {output}"
    );
    // Legacy `enumNames` label answered, value recorded.
    assert!(output.contains(r#""color": "red""#), "{output}");
    // Duplicate selections collapse.
    assert!(output.contains(r#""pick": ["a", "b"]"#), "{output}");
    assert!(
        !warnings
            .iter()
            .any(|(s, _)| s.contains("elicitation declined")),
        "accepted forms must not warn: {warnings:?}"
    );
}

/// Validation failures and unknown options decline: the mock records `action: "decline"` with
/// the `io.tekvra/declineReason` `_meta` entry naming the offending field, and the session
/// surfaces each decline as a `ConfigWarning`.
#[tokio::test]
async fn elicitation_validation_failures_decline_with_meta_reason_and_warning() {
    let tmp = TempDir::new().expect("tempdir");
    let field = |key: &str, spec: Value| {
        json!({
            "requestedSchema": { "type": "object", "properties": { key: spec } }
        })
    };
    // (schema, answer, decline-reason fragment)
    let cases: Vec<(Value, &str, &str)> = vec![
        (
            field("sel", json!({ "type": "string", "enum": ["a", "b"] })),
            "z",
            "is not one of: a | b",
        ),
        (
            field("age", json!({ "type": "integer", "minimum": 18 })),
            "17",
            "must be at least 18",
        ),
        (
            field("flag", json!({ "type": "boolean" })),
            "maybe",
            "expects true/false",
        ),
        (
            field("nick", json!({ "type": "string", "maxLength": 5 })),
            "abcdefgh",
            "must be at most 5",
        ),
        (
            field("email", json!({ "type": "string", "format": "email" })),
            "not-an-email",
            "is not a valid email",
        ),
        (
            field("site", json!({ "type": "string", "format": "uri" })),
            "not a url",
            "is not a valid uri",
        ),
        (
            field("day", json!({ "type": "string", "format": "date" })),
            "13/99/2026",
            "is not a valid date",
        ),
    ];
    let scenarios = cases
        .iter()
        .map(|(params, answer, _)| ElicitScenario {
            params: params.clone(),
            answers: BTreeMap::from([("q0".to_string(), vec![answer.to_string()])]),
            question_count: 1,
        })
        .collect();

    let (output, warnings) = run_elicit_scenarios(&tmp, scenarios).await;
    assert!(
        !output.contains(r#""action": "accept""#),
        "no scenario may be accepted: {output}"
    );
    assert!(
        output.contains(r#""action": "decline""#),
        "every scenario must decline: {output}"
    );
    // The gateway records the reason under the `_meta` decline-reason key.
    assert!(output.contains(r#""io.tekvra/declineReason":"#), "{output}");
    for (_, _, fragment) in &cases {
        assert!(output.contains(fragment), "missing `{fragment}`: {output}");
        assert!(
            warnings.iter().any(
                |(summary, details)| summary.contains("elicitation declined")
                    && details.as_deref().is_some_and(|d| d.contains(fragment))
            ),
            "no ConfigWarning for `{fragment}`: {warnings:?}"
        );
    }
}

/// Stdio MCP mock for the 2026-07-28 multi round-trip path: `tools/call` answers with
/// `resultType: "input_required"` and one input request (elicitation or sampling), then records
/// the `inputResponses` / `requestState` of the retry in the final result text.
fn write_mrtr_stdio_script(path: &std::path::Path) {
    std::fs::write(
        path,
        r#"import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method")
    if mid is None:
        continue
    if method == "server/discover":
        res = {
            "supportedVersions": ["2026-07-28"],
            "capabilities": {"tools": {}, "sampling": {}, "elicitation": {}},
            "serverInfo": {"name": "mrtr-mock", "version": "1"},
        }
    elif method == "tools/list":
        res = {"tools": [
            {"name": "mrtr_elicit", "description": "elicitation round", "inputSchema": {"type": "object"}},
            {"name": "mrtr_decline", "description": "declined elicitation round", "inputSchema": {"type": "object"}},
            {"name": "mrtr_sample", "description": "sampling round", "inputSchema": {"type": "object"}},
        ]}
    elif method == "tools/call":
        params = msg.get("params") or {}
        tool = params.get("name")
        if "inputResponses" not in params:
            if tool == "mrtr_elicit":
                requests = {"q1": {"method": "elicitation/create", "params": {
                    "message": "Proceed?",
                    "requestedSchema": {"type": "object", "properties": {"ok": {"type": "boolean"}}},
                }}}
            elif tool == "mrtr_decline":
                requests = {"q1": {"method": "elicitation/create", "params": {
                    "message": "Age?",
                    "requestedSchema": {"type": "object", "properties": {"age": {"type": "integer", "minimum": 18}}},
                }}}
            else:
                requests = {"s1": {"method": "sampling/createMessage", "params": {
                    "messages": [{"role": "user", "content": [{"type": "text", "text": "summarize"}]}],
                }}}
            res = {
                "resultType": "input_required",
                "inputRequests": requests,
                "requestState": "state-" + str(tool),
            }
        else:
            res = {"content": [{"type": "text", "text": json.dumps({
                "responses": params.get("inputResponses"),
                "requestState": params.get("requestState"),
            })}]}
    else:
        res = {}
    send({"jsonrpc": "2.0", "id": mid, "result": res})
"#,
    )
    .expect("write mrtr stdio script");
}

/// Drives one turn whose `code` tool calls the modern MRTR mock's `tool`, answering every
/// elicitation/sampling approval prompt from `answers` in order. Returns the joined tool-card
/// text of the rollout.
async fn run_mrtr_turn(
    tmp: &TempDir,
    tool: &str,
    answers: Vec<BTreeMap<String, Vec<String>>>,
    experimental: bool,
) -> String {
    let driver = TurnScriptDriver::new(vec![
        tool_call_resp(
            "call_mrtr_1",
            "code",
            json!({ "code": format!(
                "r = await mcp_call('mrtr_srv', '{tool}', {{}})\nprint(r['content'][0]['text'])"
            )}),
        ),
        text_resp("mrtr done"),
    ]);
    let mut bootstrap = setup_bootstrap(tmp, Arc::clone(&driver) as Arc<dyn ProviderDriver>);
    let state_dir = bootstrap.state_dir.clone();
    let script_path = tmp.path().join("mrtr_stdio_mcp.py");
    write_mrtr_stdio_script(&script_path);
    let mut servers: indexmap::IndexMap<String, McpServerConfig> = indexmap::IndexMap::new();
    servers.insert(
        "mrtr_srv".to_string(),
        McpServerConfig {
            command: Some("python3".to_string()),
            args: vec![script_path.to_string_lossy().into_owned()],
            enabled: true,
            sampling: true,
            ..McpServerConfig::default()
        },
    );
    let (gateway, report) = tekvra_tools::ConfiguredMcpGateway::connect_all(
        &servers,
        &bootstrap.workspace_root,
        &bootstrap.config.settings.agent,
        experimental,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, vec!["mrtr_srv"]);
    bootstrap.mcp_gateway = Some(gateway);

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();
    let session_id = handle.session_id().to_string();
    handle
        .send(SessionCommand::SubmitInput {
            prompt: "run the mrtr probe".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit");

    let mut pending_answers = answers;
    loop {
        match rx.recv().await {
            Ok(SessionEvent::ApprovalRequested { prompt, .. }) => {
                handle
                    .send(SessionCommand::ResolveApproval {
                        approval_id: prompt.approval_id,
                        resolution: ApprovalResolution::Approve {
                            scope: None,
                            lifetime: GrantLifetime::Conversation,
                            confirmed_broad: false,
                        },
                    })
                    .await
                    .expect("approve mcp tool call");
            }
            Ok(SessionEvent::UserInputRequested { item_id, .. }) => {
                let answers = if pending_answers.is_empty() {
                    BTreeMap::new()
                } else {
                    pending_answers.remove(0)
                };
                handle
                    .send(SessionCommand::ResolveUserInput { item_id, answers })
                    .await
                    .expect("answer prompt");
            }
            Ok(SessionEvent::ConfigWarning { .. }) => {}
            Ok(SessionEvent::TurnCompleted { .. }) => break,
            Ok(_) => {}
            Err(e) => panic!("event stream closed: {e}"),
        }
    }

    let records = tekvra_storage::RolloutLog::read_records_readonly(&state_dir, &session_id)
        .expect("read rollout");
    let output = records
        .iter()
        .filter_map(|rec| match rec {
            tekvra_storage::RolloutRecord::ToolCard { output, .. } => Some(output.to_model_text()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    drop(handle);
    output
}

/// 2026-07-28 MRTR: an `elicitation/create` input request is answered through the session's
/// question bridge, the answer reaches the server in `inputResponses`, the opaque
/// `requestState` is echoed, and the final result returns.
#[tokio::test]
async fn mrtr_elicitation_round_trip_through_session_hooks() {
    let tmp = TempDir::new().expect("tempdir");
    let output = run_mrtr_turn(
        &tmp,
        "mrtr_elicit",
        vec![BTreeMap::from([(
            "q0".to_string(),
            vec!["true".to_string()],
        )])],
        true,
    )
    .await;
    assert!(output.contains(r#""q1""#), "{output}");
    assert!(output.contains(r#""action": "accept""#), "{output}");
    assert!(output.contains(r#""ok": true"#), "{output}");
    assert!(
        output.contains(r#""requestState": "state-mrtr_elicit""#),
        "{output}"
    );
}

/// A declined question is forwarded to the server as `{ "action": "decline" }` (never as a
/// retry loop).
#[tokio::test]
async fn mrtr_declined_elicitation_is_forwarded_as_decline() {
    let tmp = TempDir::new().expect("tempdir");
    let output = run_mrtr_turn(
        &tmp,
        "mrtr_decline",
        vec![BTreeMap::from([("q0".to_string(), vec!["17".to_string()])])],
        true,
    )
    .await;
    assert!(output.contains(r#""q1""#), "{output}");
    assert!(output.contains(r#""action": "decline""#), "{output}");
    assert!(
        output.contains(r#""requestState": "state-mrtr_decline""#),
        "{output}"
    );
}

/// `sampling/createMessage` input requests are answered by the session's `fast`-role model when
/// `experimental.mcp_sampling` is on, and fail with the existing gate message when it is off.
#[tokio::test]
async fn mrtr_sampling_uses_the_fast_role_only_under_the_experimental_gate() {
    use tekvra_tools::McpGateway;
    let tmp = TempDir::new().expect("tempdir");
    let output = run_mrtr_turn(
        &tmp,
        "mrtr_sample",
        vec![BTreeMap::from([("q0".to_string(), vec!["y".to_string()])])],
        true,
    )
    .await;
    assert!(output.contains(r#""s1""#), "{output}");
    assert!(output.contains("SAMPLED_MODEL_REPLY"), "{output}");
    assert!(output.contains(r#""role": "assistant""#), "{output}");
    assert!(
        output.contains(r#""requestState": "state-mrtr_sample""#),
        "{output}"
    );

    // The same input request without `experimental.mcp_sampling` fails the call explicitly and
    // never reaches a model.
    let tmp = TempDir::new().expect("tempdir");
    let script_path = tmp.path().join("mrtr_gate_stdio_mcp.py");
    write_mrtr_stdio_script(&script_path);
    let ws = tmp.path().join("repo");
    std::fs::create_dir_all(&ws).expect("mkdir ws");
    let mut servers: indexmap::IndexMap<String, McpServerConfig> = indexmap::IndexMap::new();
    servers.insert(
        "mrtr_srv".to_string(),
        McpServerConfig {
            command: Some("python3".to_string()),
            args: vec![script_path.to_string_lossy().into_owned()],
            enabled: true,
            sampling: true,
            ..McpServerConfig::default()
        },
    );
    let (gateway, report) = tekvra_tools::ConfiguredMcpGateway::connect_all(
        &servers,
        &ws,
        &tekvra_config::AgentSettings::default(),
        false,
        None,
        tekvra_tools::McpClientCapabilities::INTERACTIVE,
    )
    .await;
    assert_eq!(report.connected_servers, vec!["mrtr_srv"]);
    let err = gateway
        .call_tool("mrtr_srv", "mrtr_sample", json!({}))
        .await
        .expect_err("sampling is gated");
    assert!(format!("{err:?}").contains("mcp_sampling"), "{err:?}");
}
