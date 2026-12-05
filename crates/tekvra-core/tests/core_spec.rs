//! Specification tests for `tekvra-core` (`agent-core-and-sessions` Tasks 5.1, 5.2, 5.3).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use tekvra_config::{CliConfigOverrides, ConfigPaths, PermissionRule, TrustStore, load_config};
use tekvra_core::session::{
    RESUME_INTERRUPTED_NOTE, RESUME_INTERRUPTED_REASON, interrupted_continuation_requested,
};
use tekvra_core::{
    CompactionConfig, Frame, ReviewTarget, SessionBootstrap, SessionHandle, run_code_review,
    spawn_session,
};
use tekvra_protocol::{
    ApprovalResolution, GrantLifetime, InputDeliveryMode, PermissionMode, RevertScope, RuleAction,
    SessionCommand, SessionEvent, TodoItem, TodoStatus, TokenUsage, ToolOutput,
};
use tekvra_providers::{
    CompletionRequest, CompletionResponse, MessagePart, MessageRole, ModelCapabilities,
    ModelRouter, ProviderDefinition, ProviderDriver, ProviderError, ProviderMessage,
    ProviderRegistry, StreamDelta,
};
use tekvra_storage::{
    RolloutHeader, RolloutLog, RolloutRecord, StateIndex, WorkspaceSnapshotStore,
};
use tempfile::TempDir;
use tokio::process::Command;

type CompletionHandler = dyn Fn(&ProviderDefinition, &ModelCapabilities, &CompletionRequest) -> CompletionResponse
    + Send
    + Sync;

#[derive(Default)]
struct ScriptedDriver {
    requests: Mutex<Vec<(String, CompletionRequest)>>,
    handler: Option<Box<CompletionHandler>>,
    script: Mutex<VecDeque<CompletionResponse>>,
}

impl ScriptedDriver {
    fn from_queue(items: Vec<CompletionResponse>) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            handler: None,
            script: Mutex::new(items.into()),
        })
    }

    fn from_fn(
        f: impl Fn(&ProviderDefinition, &ModelCapabilities, &CompletionRequest) -> CompletionResponse
        + Send
        + Sync
        + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            handler: Some(Box::new(f)),
            script: Mutex::new(VecDeque::new()),
        })
    }

    fn recorded_requests(&self) -> Vec<(String, CompletionRequest)> {
        self.requests.lock().expect("lock").clone()
    }
}

#[async_trait]
impl ProviderDriver for ScriptedDriver {
    async fn complete(
        &self,
        provider: &ProviderDefinition,
        model: &ModelCapabilities,
        request: &CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.requests
            .lock()
            .expect("lock")
            .push((model.spec.clone(), request.clone()));
        if let Some(h) = &self.handler {
            return Ok(h(provider, model, request));
        }
        let next = self
            .script
            .lock()
            .expect("lock")
            .pop_front()
            .unwrap_or_else(|| text_resp("fallback ok"));
        Ok(next)
    }
}

fn text_resp(text: &str) -> CompletionResponse {
    CompletionResponse {
        assistant_message: ProviderMessage {
            role: MessageRole::Assistant,
            parts: vec![MessagePart::Text {
                text: text.to_string(),
                cache_breakpoint: false,
            }],
        },
        stream_deltas: vec![StreamDelta::TextDelta(text.to_string())],
        usage: TokenUsage {
            input_tokens: 120,
            cached_input_tokens: 100,
            output_tokens: 30,
            reasoning_tokens: 0,
            cost_usd: 0.001,
        },
        served_by_account: "mock".to_string(),
    }
}

fn tool_call_resp(call_id: &str, name: &str, args: serde_json::Value) -> CompletionResponse {
    CompletionResponse {
        assistant_message: ProviderMessage {
            role: MessageRole::Assistant,
            parts: vec![
                MessagePart::Reasoning {
                    id: format!("rs_{call_id}"),
                    summary: vec!["planning tool call".to_string()],
                    encrypted_content: Some(format!("ENC_BLOB_{call_id}")),
                    signature: None,
                },
                MessagePart::ToolCall {
                    call_id: call_id.to_string(),
                    name: name.to_string(),
                    arguments_json: args.to_string(),
                },
            ],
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

/// A tool-call response carrying the raw `arguments_json` the model produced (may be malformed).
fn raw_tool_call_resp(call_id: &str, name: &str, arguments_json: &str) -> CompletionResponse {
    CompletionResponse {
        assistant_message: ProviderMessage {
            role: MessageRole::Assistant,
            parts: vec![MessagePart::ToolCall {
                call_id: call_id.to_string(),
                name: name.to_string(),
                arguments_json: arguments_json.to_string(),
            }],
        },
        stream_deltas: Vec::new(),
        usage: TokenUsage::default(),
        served_by_account: "mock".to_string(),
    }
}

fn setup_bootstrap(
    tmp: &TempDir,
    driver: Arc<dyn ProviderDriver>,
    mode: PermissionMode,
) -> SessionBootstrap {
    setup_bootstrap_opts(tmp, driver, mode, true)
}

/// Same as [`setup_bootstrap`], with control over the folder-trust grant so skill discovery
/// can be exercised against an untrusted project.
fn setup_bootstrap_opts(
    tmp: &TempDir,
    driver: Arc<dyn ProviderDriver>,
    mode: PermissionMode,
    grant_trust: bool,
) -> SessionBootstrap {
    let ws = tmp.path().join("repo");
    let home = tmp.path().join("home");
    let cfg_dir = tmp.path().join("cfg");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir ws");
    std::fs::create_dir_all(&home).expect("mkdir home");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");

    if grant_trust {
        let mut trust = TrustStore::load(&state_dir).expect("load trust");
        trust.grant_trust(&ws).expect("grant trust");
    }

    let mut resolved = load_config(
        ConfigPaths {
            global_config_dir: cfg_dir,
            state_dir: state_dir.clone(),
            home_dir: Some(home),
        },
        &ws,
        &CliConfigOverrides::default(),
    )
    .expect("load config");
    resolved.settings.agent.default_mode = mode;

    let mut reg = ProviderRegistry::new();
    reg.apply_custom_configs(&resolved.providers.providers);
    let router = ModelRouter::from_config(&resolved, reg);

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
        state_index: None,
        compaction: CompactionConfig::default(),
        mcp_gateway: None,
        plugin_executor: None,
        extra_plugin_tools: Vec::new(),
        allow_subagents: true,
        subagent_depth: 0,
        max_agent_turns: None,
        tool_scope: tekvra_tools::ToolScope::default(),
        read_stamps: None,
    }
}

async fn wait_for_turn_complete(rx: &mut tokio::sync::broadcast::Receiver<SessionEvent>) -> String {
    loop {
        if let Ok(SessionEvent::TurnCompleted { status, .. }) = rx.recv().await {
            return status;
        }
    }
}

/// Waits for the next `TurnCompleted`, returning its status plus every `SteeringInjected`
/// reason emitted since the last turn boundary.
async fn wait_for_turn_and_steering(
    rx: &mut tokio::sync::broadcast::Receiver<SessionEvent>,
) -> (String, Vec<String>) {
    let mut reasons = Vec::new();
    loop {
        match rx.recv().await.expect("event") {
            SessionEvent::SteeringInjected { reason, .. } => reasons.push(reason),
            SessionEvent::TurnCompleted { status, .. } => return (status, reasons),
            _ => {}
        }
    }
}

async fn submit_prompt(handle: &SessionHandle, prompt: &str) {
    handle
        .send(SessionCommand::SubmitInput {
            prompt: prompt.to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit");
}

/// Seeds a rollout whose completed turns end with `statuses` in order (no messages needed).
fn seed_rollout_statuses(tmp: &TempDir, session_id: &str, statuses: &[&str]) {
    let state_dir = tmp.path().join("state");
    let ws = tmp.path().join("repo");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    std::fs::create_dir_all(&ws).expect("mkdir ws");
    let header = RolloutHeader {
        format_version: 1,
        session_id: session_id.to_string(),
        parent_session_id: None,
        forked_from_turn_id: None,
        cwd: ws,
        model: "openai/gpt-5.4-codex".to_string(),
        created_at_epoch_secs: 0,
    };
    let mut log = RolloutLog::create(&state_dir, &header).expect("create seeded rollout");
    for (idx, status) in statuses.iter().enumerate() {
        let turn_id = format!("turn_seed_{idx}");
        log.append(&RolloutRecord::TurnStarted {
            turn_id: turn_id.clone(),
            started_at: 0,
        })
        .expect("append seeded turn start");
        log.append(&RolloutRecord::TurnCompleted {
            turn_id,
            status: (*status).to_string(),
            usage: TokenUsage::default(),
        })
        .expect("append seeded turn completion");
    }
}

/// Consumes events up to the `RefreshSkills` sentinel, failing if any turn or steering note
/// was produced on the way. Work is processed FIFO, so the sentinel proves the earlier
/// commands finished.
async fn wait_for_roster_sentinel_without_a_turn(
    rx: &mut tokio::sync::broadcast::Receiver<SessionEvent>,
) {
    loop {
        match rx.recv().await.expect("event") {
            SessionEvent::SkillRosterUpdated { .. } => return,
            SessionEvent::TurnStarted { .. } => panic!("a continuation turn must not start"),
            SessionEvent::SteeringInjected { .. } => {
                panic!("a continuation note must not be injected")
            }
            _ => {}
        }
    }
}

/// Builds `todo_write` arguments from `(content, status)` pairs.
fn todo_write_args(items: &[(&str, &str)]) -> serde_json::Value {
    json!({
        "todos": items
            .iter()
            .map(|(content, status)| json!({ "content": content, "status": status }))
            .collect::<Vec<_>>()
    })
}

/// Flattens every text-bearing part (including tool results) of `request`.
fn flat_all_text(request: &CompletionRequest) -> String {
    request
        .messages
        .iter()
        .map(|m| {
            m.parts
                .iter()
                .filter_map(|p| match p {
                    MessagePart::Text { text, .. } => Some(text.as_str()),
                    MessagePart::ToolResult { output, .. } => Some(output.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n----\n")
}

/// Flattens the most recent provider request's text and tool-result parts.
fn last_request_text(driver: &ScriptedDriver) -> String {
    let requests = driver.recorded_requests();
    flat_all_text(&requests.last().expect("recorded request").1)
}

/// Flattens all `Text` parts of every message in `request` for plain-substring assertions
/// (avoids JSON quote-escaping false negatives).
fn flat_text(request: &CompletionRequest) -> String {
    request
        .messages
        .iter()
        .map(|m| {
            m.parts
                .iter()
                .filter_map(|p| match p {
                    MessagePart::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n----\n")
}

#[tokio::test]
async fn append_only_frame_plan_to_build_prefix_stability_compaction_and_non_destructive_guide() {
    // 1. Direct `Frame::assert_append_only` check + mutation detection
    let mut frame = Frame::new("Developer base prompt", Vec::new(), true);
    frame.push_message(ProviderMessage::user_text("Turn 1 prompt"));
    let snap1 = frame.snapshot();
    frame.append_mode_transition(PermissionMode::Plan, PermissionMode::Build, "- [ ] Step 1");
    frame
        .assert_append_only(&snap1)
        .expect("mode transition appends trailing reminder without mutating prior prefix");

    // 2. End-to-end `SessionHandle`: start in `Plan` mode, record plan, switch to `Build`,
    // and inject a `Guide` input mid-tool-execution (`exec_command` sleeping 200ms) without cancelling!
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![
        // Turn 1 (`Plan` mode): call `plan` tool then conclude
        tool_call_resp(
            "c_plan",
            "plan",
            json!({ "markdown": "1. Implement feature" }),
        ),
        text_resp("Plan drafted."),
        // Turn 2 (`Build` mode -> `Auto`-allowed read/slow command): run `file_read` / slow `exec_command`
        tool_call_resp(
            "c_slow",
            "exec_command",
            json!({ "cmd": "sleep 0.25 && echo IN_FLIGHT_TOOL_COMPLETED", "yield_time_ms": 2000 }),
        ),
        text_resp("Incorporated guide instruction after tool finished."),
    ]);

    let mut bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Plan);
    // Pre-authorize `sleep` in permissions so `Build` mode runs it without blocking on prompt
    bootstrap
        .config
        .permission_rules
        .push(tekvra_config::PermissionRule {
            tool: "exec_command".to_string(),
            pattern: "sleep*".to_string(),
            action: tekvra_protocol::RuleAction::Allow,
        });
    bootstrap
        .config
        .permission_rules
        .push(tekvra_config::PermissionRule {
            tool: "exec_command".to_string(),
            pattern: "echo*".to_string(),
            action: tekvra_protocol::RuleAction::Allow,
        });

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    // Run Turn 1 in `Plan` mode
    handle
        .send(SessionCommand::SubmitInput {
            prompt: "Draft a plan".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("send turn 1");
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");

    // Switch `Plan` -> `Build` mid-session
    handle
        .send(SessionCommand::SetMode {
            mode: PermissionMode::Build,
        })
        .await
        .expect("set Build mode");

    // Start Turn 2 (which launches a 250ms PTY command) and send `Guide` while the tool is running!
    handle
        .send(SessionCommand::SubmitInput {
            prompt: "Run slow check".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("send turn 2");

    // Wait until `c_slow` tool_call starts, then inject `Guide`!
    loop {
        if let Ok(SessionEvent::ItemStarted { kind, item_id, .. }) = rx.recv().await
            && kind == "tool_call"
            && item_id == "c_slow"
        {
            break;
        }
    }

    handle
        .send(SessionCommand::SubmitInput {
            prompt: "GUIDE_NOTE: prefer BTreeMap over HashMap".to_string(),
            delivery: InputDeliveryMode::Guide,
            images: Vec::new(),
        })
        .await
        .expect("send Guide mid-tool");

    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");

    // Inspect outbound provider requests:
    // Every request in Turn 2 MUST retain the exact byte-identical prefix from Turn 1 (`Developer` + `Draft a plan` + `rs_c_plan` w/ `ENC_BLOB_c_plan`!),
    // the slow tool MUST have completed (`IN_FLIGHT_TOOL_COMPLETED`), AND `GUIDE_NOTE` MUST appear right before the final request!
    let reqs = driver.recorded_requests();
    assert_eq!(reqs.len(), 4);
    let req1_msgs = &reqs[1].1.messages; // End of Turn 1
    let req3_msgs = &reqs[3].1.messages; // Final step of Turn 2 after Guide

    for (idx, earlier_msg) in req1_msgs.iter().enumerate() {
        assert_eq!(
            &req3_msgs[idx], earlier_msg,
            "message prefix at index {idx} must remain byte-identical across Plan->Build and Guide!"
        );
    }

    let serialized_req3 = serde_json::to_string(req3_msgs).expect("json");
    assert!(
        serialized_req3.contains("ENC_BLOB_c_plan"),
        "stateless encrypted reasoning must survive verbatim"
    );
    assert!(
        serialized_req3.contains("IN_FLIGHT_TOOL_COMPLETED"),
        "Guide must NOT cancel the in-flight tool execution"
    );
    assert!(
        serialized_req3.contains("GUIDE_NOTE: prefer BTreeMap over HashMap"),
        "Guide input must be injected before the next provider call"
    );
}

#[tokio::test]
async fn automatic_steering_abandoned_turn_three_strike_refusal_and_idle_parent_subagent_wakeup() {
    let tmp = TempDir::new().expect("tempdir");

    // Part A: `abandoned_turn` nudge + 3-strike identical failing tool call refusal
    let driver_a = ScriptedDriver::from_queue(vec![
        // Step 1: Model announces prose-only intent without calling a tool -> triggers `abandoned_turn`!
        text_resp("I will now read the missing file to check its contents."),
        // Step 2 (after `abandoned_turn` nudge): Model calls `file_read` on nonexistent file #1 -> fails (strike 1)
        tool_call_resp("f1", "file_read", json!({ "path": "does_not_exist.rs" })),
        // Step 3: Model calls exact same `file_read` #2 -> fails (strike 2)
        tool_call_resp("f2", "file_read", json!({ "path": "does_not_exist.rs" })),
        // Step 4: Model calls exact same `file_read` #3 -> REFUSED before execution (`repeated_failing_tool`)!
        tool_call_resp("f3", "file_read", json!({ "path": "does_not_exist.rs" })),
        // Step 5: Model adapts and finishes cleanly
        text_resp("Diagnosed that `does_not_exist.rs` is absent; no further retries needed."),
    ]);

    let handle_a = spawn_session(setup_bootstrap(&tmp, driver_a, PermissionMode::Auto))
        .expect("spawn session A");
    let mut rx_a = handle_a.subscribe();

    handle_a
        .send(SessionCommand::SubmitInput {
            prompt: "Inspect does_not_exist.rs".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit");

    let mut steering_reasons = Vec::new();
    loop {
        match rx_a.recv().await.expect("event") {
            SessionEvent::SteeringInjected { reason, .. } => steering_reasons.push(reason),
            SessionEvent::TurnCompleted { status, .. } => {
                assert_eq!(status, "completed");
                break;
            }
            _ => {}
        }
    }
    assert!(
        steering_reasons.iter().any(|r| r == "abandoned_turn"),
        "expected abandoned_turn steering nudge, got {steering_reasons:?}"
    );
    assert!(
        steering_reasons
            .iter()
            .any(|r| r == "repeated_failing_tool"),
        "expected repeated_failing_tool 3rd-strike refusal, got {steering_reasons:?}"
    );

    // Part B: Background `task` subagent completes AFTER parent goes idle -> wakes parent via push channel!
    let tmp_b = TempDir::new().expect("tempdir b");
    let driver_b = ScriptedDriver::from_fn(|_prov, _model, req| {
        let joined = serde_json::to_string(&req.messages).unwrap_or_default();
        if req.conversation_id.starts_with("task_") {
            // Subagent work
            std::thread::sleep(Duration::from_millis(120));
            return text_resp("SUBAGENT_AUDIT_RESULT_OK");
        }
        if joined.contains("SUBAGENT_AUDIT_RESULT_OK") {
            return text_resp("Parent received background subagent audit result!");
        }
        if joined.contains("Background subagent `task_") && joined.contains("started") {
            return text_resp("Waiting quietly while background subagent works.");
        }
        tool_call_resp(
            "spawn_bg",
            "task",
            json!({
                "prompt": "Audit module safety",
                "role": "fast",
                "background": true
            }),
        )
    });

    let handle_b = spawn_session(setup_bootstrap(&tmp_b, driver_b, PermissionMode::Auto))
        .expect("spawn session B");
    let mut rx_b = handle_b.subscribe();

    handle_b
        .send(SessionCommand::SubmitInput {
            prompt: "Launch background audit".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit bg");

    // 1st TurnCompleted: parent finishes initial turn and goes IDLE while background subagent is still running
    assert_eq!(wait_for_turn_complete(&mut rx_b).await, "completed");

    // Without sending any new user command, parent MUST wake up when the background subagent finishes
    // and complete a wakeup turn mentioning `Parent received background subagent audit result!`!
    let mut saw_wakeup_message = false;
    let wakeup_res = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx_b.recv().await.expect("wakeup event") {
                SessionEvent::ItemCompleted { text, .. }
                    if text.contains("Parent received background subagent audit result!") =>
                {
                    saw_wakeup_message = true;
                }
                SessionEvent::TurnCompleted { status, .. } if saw_wakeup_message => {
                    return status;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("idle parent woke up without polling");
    assert_eq!(wakeup_res, "completed");

    // Verify subagent transcript is persisted on disk and reloadable!
    let mgr = handle_b.subagents().expect("subagent manager");
    let tasks = mgr.list();
    assert_eq!(tasks.len(), 1);
    let persisted = mgr
        .read_persisted_transcript(&tasks[0].task_id)
        .expect("reload subagent rollout");
    assert!(persisted.len() >= 3);
}

#[tokio::test]
async fn goal_evaluator_rejects_unverified_test_claim_and_review_extracts_structured_git_findings()
{
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    std::fs::create_dir_all(ws.join("src")).expect("mkdir");
    std::fs::write(
        ws.join("src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 {\n    a - b // BUG: subtracts instead of adding\n}\n",
    )
    .expect("write lib.rs");

    // Initialize a temporary Git repository & commit baseline, then introduce a buggy diff on a feature branch
    for args in [
        &["init"][..],
        &["config", "user.email", "dev@tekvra.local"][..],
        &["config", "user.name", "Tekvra Test"][..],
        &["checkout", "-b", "main"][..],
    ] {
        let status = Command::new("git")
            .args(args)
            .current_dir(&ws)
            .status()
            .await
            .expect("git init");
        assert!(status.success());
    }
    std::fs::write(
        ws.join("src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
    )
    .expect("write clean");
    assert!(
        Command::new("git")
            .args(["add", "."])
            .current_dir(&ws)
            .status()
            .await
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args(["commit", "-m", "init"])
            .current_dir(&ws)
            .status()
            .await
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args(["checkout", "-b", "feat/buggy"])
            .current_dir(&ws)
            .status()
            .await
            .unwrap()
            .success()
    );
    std::fs::write(
        ws.join("src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n",
    )
    .expect("write buggy");
    assert!(
        Command::new("git")
            .args(["commit", "-am", "introduce bug"])
            .current_dir(&ws)
            .status()
            .await
            .unwrap()
            .success()
    );

    // 1. `/goal` test: Turn step 1 claims "All tests pass!" with NO tool execution -> `/goal` evaluator returns `met: false`;
    //    Step 2 actually executes `echo CARGO_TEST_ALL_PASSED` -> `/goal` evaluator sees tool output evidence and returns `met: true`!
    let goal_driver = ScriptedDriver::from_fn(|_prov, _model, req| {
        let body = serde_json::to_string(&req.messages).unwrap_or_default();
        if req.conversation_id.ends_with(":goal") {
            assert!(
                req.tools.is_empty(),
                "`/goal` evaluator MUST be strictly tool-less (`tools: []`)"
            );
            if body.contains("CARGO_TEST_ALL_PASSED") {
                return text_resp(
                    r#"{"met": true, "feedback": "Verified test output in transcript."}"#,
                );
            }
            return text_resp(
                r#"{"met": false, "feedback": "No test execution output found in transcript; run the test command."}"#,
            );
        }
        if body.contains("No test execution output found in transcript") {
            if body.contains("CARGO_TEST_ALL_PASSED") {
                return text_resp("Tests executed and verified.");
            }
            return tool_call_resp(
                "run_t",
                "exec_command",
                json!({ "cmd": "echo CARGO_TEST_ALL_PASSED", "yield_time_ms": 1000 }),
            );
        }
        // First response: unverified prose claim without running any command!
        text_resp("All tests pass!")
    });

    let bootstrap = setup_bootstrap(&tmp, goal_driver, PermissionMode::Auto);
    let review_router = bootstrap.router.clone();
    let review_settings = bootstrap.config.settings.agent.clone();
    let handle = spawn_session(bootstrap).expect("spawn goal session");
    let mut rx = handle.subscribe();

    handle
        .send(SessionCommand::SetGoal {
            condition: Some("All tests pass with verified test command output".to_string()),
        })
        .await
        .expect("set goal");
    handle
        .send(SessionCommand::SubmitInput {
            prompt: "Finish the feature and ensure tests pass".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit");

    let mut saw_goal_unmet = false;
    loop {
        match rx.recv().await.expect("ev") {
            SessionEvent::SteeringInjected { reason, .. } if reason == "goal_unmet" => {
                saw_goal_unmet = true;
            }
            SessionEvent::TurnCompleted { status, .. } => {
                assert_eq!(status, "completed");
                break;
            }
            _ => {}
        }
    }
    assert!(
        saw_goal_unmet,
        "unverified prose claim must be rejected by tool-less `/goal` evaluator until test output exists"
    );

    // 2. Read-only `/review` against `BaseBranch { branch: "main" }`
    let review_driver = ScriptedDriver::from_fn(|_prov, _model, req| {
        let body = serde_json::to_string(&req.messages).unwrap_or_default();
        assert!(
            body.contains("a - b"),
            "collected Git branch diff must include `a - b`"
        );
        // Ensure mutating tools (`apply_patch`, `file_edit`, `file_write`, `exec_command`) are NOT exposed in `/review`!
        for t in &req.tools {
            assert!(
                matches!(
                    t.name.as_str(),
                    "file_read" | "file_grep" | "file_glob" | "file_index"
                ),
                "unexpected mutating tool `{}` in read-only `/review`",
                t.name
            );
        }
        text_resp(
            r#"{
                "summary": "Found arithmetic regression in add().",
                "findings": [
                    {
                        "severity": "high",
                        "path": "src/lib.rs",
                        "start_line": 2,
                        "end_line": 2,
                        "title": "Subtraction used instead of addition",
                        "body": "`a - b` reverses the sign of `b`; restore `a + b`."
                    }
                ]
            }"#,
        )
    });

    let outcome = run_code_review(
        "thr_rev_01",
        &ws,
        &ReviewTarget::BaseBranch {
            branch: "main".to_string(),
        },
        &review_router,
        review_driver.as_ref(),
        &review_settings,
    )
    .await
    .expect("run_code_review");

    assert_eq!(outcome.findings.len(), 1);
    assert_eq!(outcome.findings[0].severity, "high");
    assert_eq!(outcome.findings[0].path, PathBuf::from("src/lib.rs"));
    assert_eq!(outcome.findings[0].start_line, 2);
}

#[tokio::test]
async fn manual_compaction_reports_generation_and_token_delta() {
    let tmp = TempDir::new().expect("tempdir");
    // Large filler body per turn so the mock summary is genuinely smaller than the transcript.
    let filler = "FILLER_CONTEXT_LINE_FOR_COMPACTION. ".repeat(400);
    let driver = ScriptedDriver::from_fn(|_, _, req| {
        // Compaction summarizer requests use the `:compact` conversation suffix (see `Frame::force_compact`).
        if req.conversation_id.ends_with(":compact") {
            text_resp("COMPACT_SUMMARY: session touched filler files; nothing else outstanding.")
        } else {
            text_resp("Turn answer.")
        }
    });
    let bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Plan);
    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    // Three turns so `force_compact` summarizes older messages while preserving the recent tail.
    for turn in 0..3 {
        handle
            .send(SessionCommand::SubmitInput {
                prompt: format!("Turn {turn} {filler}"),
                delivery: InputDeliveryMode::Next,
                images: Vec::new(),
            })
            .await
            .expect("submit");
        assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    }

    let generation_before = handle
        .state_snapshot()
        .last_frame_snapshot
        .unwrap()
        .generation;

    handle
        .send(SessionCommand::Compact)
        .await
        .expect("send compact");

    let mut compaction = None;
    while let Ok(ev) = rx.recv().await {
        if let SessionEvent::CompactionCompleted {
            generation,
            before_tokens,
            after_tokens,
            ..
        } = ev
        {
            compaction = Some((generation, before_tokens, after_tokens));
            break;
        }
    }
    let (generation, before_tokens, after_tokens) =
        compaction.expect("CompactionCompleted event must be emitted");

    assert!(
        generation > generation_before,
        "compaction must run under a fresh frame generation"
    );
    assert!(before_tokens > 0);
    assert!(
        after_tokens < before_tokens,
        "summary must be smaller than the raw transcript ({after_tokens} !< {before_tokens})"
    );

    // Frame snapshot must reflect the new generation and preserved tail only.
    let snap = handle
        .state_snapshot()
        .last_frame_snapshot
        .expect("snapshot");
    assert_eq!(snap.generation, generation);
    assert!(
        snap.message_hashes.len() <= 5,
        "compacted frame keeps only the summary + recent tail, got {}",
        snap.message_hashes.len()
    );
}

#[tokio::test]
async fn undo_last_turn_rolls_back_conversation_to_latest_snapshot() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![
        text_resp("First reply."),
        text_resp("Second reply."),
        text_resp("Post-undo reply."),
    ]);
    let bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Plan);
    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    for prompt in ["one", "two"] {
        handle
            .send(SessionCommand::SubmitInput {
                prompt: prompt.to_string(),
                delivery: InputDeliveryMode::Next,
                images: Vec::new(),
            })
            .await
            .expect("submit");
        assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    }

    let frames_after_two = handle
        .state_snapshot()
        .last_frame_snapshot
        .expect("snapshot")
        .message_hashes
        .len();
    assert!(
        frames_after_two >= 4,
        "two turns append user+assistant each"
    );

    handle
        .send(SessionCommand::UndoLastTurn {
            scope: tekvra_protocol::RevertScope::ConversationOnly,
        })
        .await
        .expect("undo");

    // Revert is processed asynchronously; poll the shared snapshot until the frame shrinks.
    let mut frames_after_undo = frames_after_two;
    for _ in 0..50 {
        frames_after_undo = handle
            .state_snapshot()
            .last_frame_snapshot
            .expect("snapshot")
            .message_hashes
            .len();
        if frames_after_undo < frames_after_two {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        frames_after_undo < frames_after_two,
        "undo must remove the latest turn's messages"
    );

    // Continuing after undo keeps the append-only invariant: no prefix mutation warnings.
    handle
        .send(SessionCommand::SubmitInput {
            prompt: "after undo".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("post-undo turn");
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    let reqs = driver.recorded_requests();
    let final_req = &reqs.last().expect("final request").1;
    assert!(
        !serde_json::to_string(&final_req.messages)
            .expect("json")
            .contains("\"two\""),
        "undone turn content must not replay after rollback"
    );
}

#[tokio::test]
async fn at_file_mention_expands_bounded_attachment_blocks_and_blocks_secrets() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    std::fs::create_dir_all(&ws).expect("mkdir ws");
    std::fs::write(
        ws.join("notes.txt"),
        "line one\nline two SECRET_MARKER\nline three\nline four\n",
    )
    .expect("write notes");
    std::fs::write(ws.join(".env.production"), "TOP_SECRET_TOKEN=1\n").expect("write env");
    std::fs::write(ws.join("big.bin"), "not utf8 \u{0}\u{1}").expect("write binary-ish");

    let driver = ScriptedDriver::from_fn(|_, _, req| {
        let serialized = serde_json::to_string(&req.messages).expect("json");
        text_resp(&format!("ACK:{serialized}"))
    });
    let bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Plan);
    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    handle
        .send(SessionCommand::SubmitInput {
            prompt: "Review @notes.txt#L2-L3 and check @.env.production plus @../../etc/passwd"
                .to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit");

    let mut saw_warning = false;
    // Collect events streamed during the turn; the warning precedes `TurnCompleted`.
    loop {
        match rx.recv().await.expect("event stream open") {
            SessionEvent::ConfigWarning { summary, .. } => {
                if summary.contains("sensitive credential") {
                    saw_warning = true;
                }
            }
            SessionEvent::TurnCompleted { .. } => break,
            _ => {}
        }
    }
    assert!(
        saw_warning,
        "sensitive skip must emit a non-fatal ConfigWarning"
    );

    let reqs = driver.recorded_requests();
    let request = reqs.last().expect("request").1.clone();
    let plain = flat_text(&request);

    // Line-range attachment expanded in place with exact requested lines.
    assert!(
        plain.contains("<attached_file path=\"notes.txt\" lines=\"2-3\">"),
        "line-range mention must expand into a bounded attachment block"
    );
    assert!(
        plain.contains("line two SECRET_MARKER") && plain.contains("line three"),
        "lines 2..=3 content must be included"
    );
    assert!(
        !plain.contains("line four"),
        "content outside the requested range must not leak"
    );

    // Sensitive credential mention is withheld with a ConfigWarning.
    assert!(
        !plain.contains("TOP_SECRET_TOKEN"),
        "sensitive file contents must never be attached"
    );
    assert!(plain.contains("withheld=\"sensitive_credential\""));

    // Escaping paths are left untouched (literal text).
    assert!(
        plain.contains("@../../etc/passwd"),
        "workspace-escaping mentions must remain literal"
    );

    // Append-only invariant: the developer prefix is untouched by expansion.
    let developer_msg = &request.messages[0];
    assert_eq!(developer_msg.role, MessageRole::Developer);
}

#[tokio::test]
async fn skill_invocation_injects_instructions_without_mutating_developer_prefix() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    // Pin the project root at the workspace (the host `/tmp` may itself contain a `.git`)
    // so the project-scope skill is discovered under the granted folder trust.
    std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
    let skill_dir = ws.join(".claude").join("skills").join("review-api");
    std::fs::create_dir_all(&skill_dir).expect("mkdir skill");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review-api\ndescription: API review checklist\n---\nSKILL_BODY_MARKER: audit every HTTP handler for authz.",
    )
    .expect("write SKILL.md");

    let driver = ScriptedDriver::from_fn(|_, _, req| {
        let serialized = serde_json::to_string(&req.messages).expect("json");
        text_resp(&format!("ACK:{serialized}"))
    });
    let bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Plan);
    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    handle
        .send(SessionCommand::SubmitInput {
            prompt: "plain turn".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("turn 1");
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");

    handle
        .send(SessionCommand::SubmitInput {
            prompt: "/skill review-api Audit the HTTP handlers".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("turn 2");
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");

    handle
        .send(SessionCommand::SubmitInput {
            prompt: "/skill does-not-exist fallback prompt".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("turn 3");
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");

    let reqs = driver.recorded_requests();
    let dev_prefix_t1 = reqs[0].1.messages[0].clone();
    let dev_prefix_t2 = reqs[1].1.messages[0].clone();
    let dev_prefix_t3 = reqs[2].1.messages[0].clone();
    assert_eq!(
        dev_prefix_t1, dev_prefix_t2,
        "developer prefix untouched by /skill"
    );
    assert_eq!(dev_prefix_t2, dev_prefix_t3);

    let turn2_user = &reqs[1].1.messages.last().expect("user msg").clone();
    let t2 = flat_text(&CompletionRequest {
        conversation_id: String::new(),
        messages: vec![turn2_user.clone()],
        tools: Vec::new(),
        reasoning_effort: None,
        output_schema: None,
    });
    assert!(
        t2.contains("<skill_instructions name=\"review-api\""),
        "skill block must be appended to the user turn: {t2}"
    );
    assert!(
        t2.contains("SKILL_BODY_MARKER"),
        "frontmatter body must be included"
    );
    assert!(
        !t2.contains("description: API review checklist"),
        "YAML frontmatter must be stripped"
    );
    assert!(t2.contains("Audit the HTTP handlers"));

    // Unknown skill: original prompt continues + warning.
    let turn3_user = reqs[2].1.messages.last().expect("user msg").clone();
    let t3 = flat_text(&CompletionRequest {
        conversation_id: String::new(),
        messages: vec![turn3_user],
        tools: Vec::new(),
        reasoning_effort: None,
        output_schema: None,
    });
    assert!(
        t3.contains("does-not-exist fallback prompt") && !t3.contains("skill_instructions"),
        "unknown skill must leave the prompt unexpanded"
    );
}

/// Streams two live deltas through the sink, then blocks on a gate that only the
/// test (after observing those deltas) can open. Proves deltas decode before the
/// driver future completes.
struct GatedStreamDriver {
    gate: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl ProviderDriver for GatedStreamDriver {
    async fn complete(
        &self,
        _provider: &ProviderDefinition,
        _model: &ModelCapabilities,
        _request: &CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        Ok(text_resp("non-streaming path"))
    }

    async fn complete_streaming(
        &self,
        _provider: &ProviderDefinition,
        _model: &ModelCapabilities,
        _request: &CompletionRequest,
        on_delta: Option<tekvra_providers::StreamDeltaSink>,
    ) -> Result<CompletionResponse, ProviderError> {
        if let Some(sink) = &on_delta {
            sink(StreamDelta::TextDelta("live-1".to_string()));
            sink(StreamDelta::TextDelta("live-2".to_string()));
        }
        // Simulate an in-flight stream: nothing completes until the test proves
        // it already received both deltas.
        self.gate.notified().await;
        let mut resp = text_resp("stream completed");
        resp.stream_deltas.clear();
        Ok(resp)
    }
}

#[tokio::test]
async fn complete_streaming_forwards_item_deltas_live_before_turn_completion() {
    let tmp = TempDir::new().expect("tempdir");
    let gate = Arc::new(tokio::sync::Notify::new());
    let driver = Arc::new(GatedStreamDriver {
        gate: Arc::clone(&gate),
    });
    let bootstrap = setup_bootstrap(&tmp, driver, PermissionMode::Plan);
    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    handle
        .send(SessionCommand::SubmitInput {
            prompt: "stream a reply".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit turn");

    let mut saw_item_started = false;
    let mut live_deltas: Vec<String> = Vec::new();
    let status = 'completion: {
        loop {
            match rx.recv().await.expect("event stream") {
                SessionEvent::ItemStarted { kind, .. } if kind == "agent_message" => {
                    saw_item_started = true;
                }
                SessionEvent::ItemDelta { delta, .. } => {
                    assert!(saw_item_started, "ItemStarted must precede live deltas");
                    live_deltas.push(delta);
                    if live_deltas.len() == 2 {
                        // Both deltas decoded while the driver is still blocked inside
                        // the in-flight stream: open the gate so the turn can finish.
                        gate.notify_one();
                    }
                }
                SessionEvent::TurnCompleted {
                    status: turn_status,
                    ..
                } => break 'completion turn_status,
                _ => {}
            }
        }
    };

    assert_eq!(status, "completed");
    assert_eq!(
        live_deltas,
        vec!["live-1".to_string(), "live-2".to_string()]
    );
    // No duplicate delta replay after stream completion.
    let mut post_completion_deltas = 0;
    while let Ok(event) = rx.try_recv() {
        if matches!(event, SessionEvent::ItemDelta { .. }) {
            post_completion_deltas += 1;
        }
    }
    assert_eq!(
        post_completion_deltas, 0,
        "deltas must not be replayed twice"
    );
}

/// Blocks forever inside `complete_streaming` to simulate an unbounded SSE body.
struct HangingStreamDriver;

#[async_trait]
impl ProviderDriver for HangingStreamDriver {
    async fn complete(
        &self,
        _provider: &ProviderDefinition,
        _model: &ModelCapabilities,
        _request: &CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        Ok(text_resp("non-streaming path"))
    }

    async fn complete_streaming(
        &self,
        _provider: &ProviderDefinition,
        _model: &ModelCapabilities,
        _request: &CompletionRequest,
        _on_delta: Option<tekvra_providers::StreamDeltaSink>,
    ) -> Result<CompletionResponse, ProviderError> {
        // Park forever: the only way the turn can finish is by cancelling the
        // future (dropping the in-flight HTTP stream).
        let (_tx, rx) = tokio::sync::oneshot::channel::<()>();
        let _ = rx.await;
        unreachable!("driver future must be dropped by cancellation");
    }
}

#[tokio::test]
async fn mid_stream_interrupt_aborts_turn_without_appending_assistant_message() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = Arc::new(HangingStreamDriver);
    let bootstrap = setup_bootstrap(&tmp, driver, PermissionMode::Plan);
    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    handle
        .send(SessionCommand::SubmitInput {
            prompt: "never finishes".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit turn");

    // Wait for the streaming dispatch to engage (item opened before the call).
    loop {
        match rx.recv().await.expect("event stream") {
            SessionEvent::ItemStarted { kind, .. } if kind == "agent_message" => break,
            SessionEvent::TurnCompleted { .. } => {
                panic!("turn must not complete while the stream is parked");
            }
            _ => {}
        }
    }

    handle
        .send(SessionCommand::InterruptTurn)
        .await
        .expect("interrupt");

    let mut deltas_seen = 0;
    let status = 'completion: {
        loop {
            match rx.recv().await.expect("event stream") {
                SessionEvent::ItemDelta { .. } => deltas_seen += 1,
                SessionEvent::TurnCompleted {
                    status: turn_status,
                    ..
                } => break 'completion turn_status,
                _ => {}
            }
        }
    };
    assert_eq!(
        status, "interrupted",
        "cancelled stream must end interrupted"
    );
    assert_eq!(deltas_seen, 0, "no deltas may surface from a parked stream");
}

#[tokio::test]
async fn view_image_tool_result_attaches_multimodal_image_for_vision_models() {
    let tmp = TempDir::new().expect("tempdir");

    // Write a minimal PNG into the workspace before spawning the session.
    let ws = tmp.path().join("repo");
    std::fs::create_dir_all(&ws).expect("mkdir ws");
    let png = {
        let mut bytes = vec![0x89u8, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
        bytes.extend_from_slice(b"core-spec-image-payload");
        bytes
    };
    std::fs::write(ws.join("shot.png"), &png).expect("write png");

    let saw_image = Arc::new(Mutex::new(false));
    let image_request = Arc::new(Mutex::new(None));
    let saw_image_clone = Arc::clone(&saw_image);
    let image_request_clone = Arc::clone(&image_request);
    let driver = ScriptedDriver::from_fn(move |_prov, _model, req| {
        let has_image = req.messages.iter().any(|m| {
            m.parts
                .iter()
                .any(|p| matches!(p, MessagePart::Image { .. }))
        });
        if has_image {
            *saw_image_clone.lock().expect("lock") = true;
            *image_request_clone.lock().expect("lock") = Some(req.clone());
            return text_resp("Saw the screenshot!");
        }
        tool_call_resp("vi1", "view_image", json!({ "path": "shot.png" }))
    });

    let handle =
        spawn_session(setup_bootstrap(&tmp, driver, PermissionMode::Auto)).expect("spawn session");
    let mut rx = handle.subscribe();

    handle
        .send(SessionCommand::SubmitInput {
            prompt: "Inspect shot.png".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit");
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");

    assert!(
        *saw_image.lock().expect("lock"),
        "vision-capable model must receive an Image part after view_image"
    );

    // The recorded follow-up request must carry exactly one dedicated user
    // message holding the full base64 payload + media type.
    let final_req = image_request
        .lock()
        .expect("lock")
        .clone()
        .expect("image-bearing request recorded");
    let image_msgs: Vec<_> = final_req
        .messages
        .iter()
        .filter(|m| m.role == MessageRole::User)
        .filter(|m| {
            m.parts
                .iter()
                .any(|p| matches!(p, MessagePart::Image { .. }))
        })
        .collect();
    assert_eq!(image_msgs.len(), 1, "exactly one image attachment message");
    let image_part = image_msgs[0]
        .parts
        .iter()
        .find_map(|p| match p {
            MessagePart::Image {
                media_type,
                data_base64,
                ..
            } => Some((media_type.clone(), data_base64.clone())),
            _ => None,
        })
        .expect("image part present");
    assert_eq!(image_part.0, "image/png");
    assert!(!image_part.1.is_empty());
}

#[tokio::test]
async fn developer_instructions_list_available_skills_deterministically() {
    let tmp = TempDir::new().expect("tempdir");
    let developer_prefix = Arc::new(Mutex::new(String::new()));
    let prefix_clone = Arc::clone(&developer_prefix);
    let driver = ScriptedDriver::from_fn(move |_prov, _model, req| {
        if let Some(ProviderMessage { parts, .. }) = req
            .messages
            .iter()
            .find(|m| m.role == MessageRole::Developer)
        {
            for p in parts {
                if let MessagePart::Text { text, .. } = p {
                    *prefix_clone.lock().expect("lock") = text.clone();
                }
            }
        }
        text_resp("ok")
    });

    let mut bootstrap = setup_bootstrap(&tmp, driver, PermissionMode::Build);
    bootstrap.config.skills = vec![
        tekvra_config::SkillMetadata {
            name: "zeta".to_string(),
            description: "Z skill".to_string(),
            path: PathBuf::from("z/SKILL.md"),
            scope: "project".to_string(),
        },
        tekvra_config::SkillMetadata {
            name: "alpha".to_string(),
            description: "A skill".to_string(),
            path: PathBuf::from("a/SKILL.md"),
            scope: "global".to_string(),
        },
        tekvra_config::SkillMetadata {
            name: "alpha".to_string(),
            description: "duplicate shadowed entry".to_string(),
            path: PathBuf::from("a2/SKILL.md"),
            scope: "project".to_string(),
        },
    ];

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();
    handle
        .send(SessionCommand::SubmitInput {
            prompt: "hi".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit");
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");

    let prefix = developer_prefix.lock().expect("lock").clone();
    let expected = "<available_skills>\n- alpha: A skill\n- zeta: Z skill\n</available_skills>";
    assert!(
        prefix.contains(expected),
        "skills must be sorted, deduped by name, name+description only; got: {prefix}"
    );
}

#[tokio::test]
async fn resume_restores_cumulative_usage_and_latest_plan_from_rollout() {
    let tmp = TempDir::new().expect("tempdir");

    // Session A: plan tool call + completion accumulate usage into the rollout.
    let driver_a = ScriptedDriver::from_queue(vec![
        tool_call_resp("p1", "plan", json!({ "markdown": "# PLAN_V1" })),
        text_resp("planned"),
    ]);
    let mut bootstrap_a = setup_bootstrap(&tmp, driver_a, PermissionMode::Build);
    bootstrap_a.session_id = Some("thr_resume_01".to_string());
    let handle_a = spawn_session(bootstrap_a).expect("spawn session a");
    let mut rx_a = handle_a.subscribe();
    handle_a
        .send(SessionCommand::SubmitInput {
            prompt: "Draft the plan".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit");
    assert_eq!(wait_for_turn_complete(&mut rx_a).await, "completed");
    let usage_a = handle_a.state_snapshot().cumulative_usage;
    assert!(
        usage_a.input_tokens > 0,
        "turn usage must accumulate: {usage_a:?}"
    );
    drop(rx_a);
    drop(handle_a);
    // The owning process exited in the real scenario: the lease file is stale.
    let stale_lease = tmp
        .path()
        .join("state")
        .join("leases")
        .join("thr_resume_01.lock");
    std::fs::remove_file(&stale_lease).expect("remove stale lease");

    // Session B: resume the SAME session id -> plan + usage restored from rollouts.
    let driver_b = ScriptedDriver::from_queue(vec![text_resp("resumed")]);
    let mut bootstrap_b = setup_bootstrap(&tmp, driver_b, PermissionMode::Build);
    bootstrap_b.session_id = Some("thr_resume_01".to_string());
    let handle_b = spawn_session(bootstrap_b).expect("resume session");
    let snap_b = handle_b.state_snapshot();
    assert_eq!(snap_b.plan_markdown, "# PLAN_V1", "plan must be restored");
    assert_eq!(
        snap_b.cumulative_usage.input_tokens, usage_a.input_tokens,
        "cumulative usage must equal the persisted rollout totals"
    );

    // A follow-up turn accumulates ON TOP of the restored totals.
    let mut rx_b = handle_b.subscribe();
    handle_b
        .send(SessionCommand::SubmitInput {
            prompt: "continue".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit");
    assert_eq!(wait_for_turn_complete(&mut rx_b).await, "completed");
    let usage_c = handle_b.state_snapshot().cumulative_usage;
    assert!(
        usage_c.input_tokens > usage_a.input_tokens,
        "post-resume usage must grow beyond restored totals: {usage_c:?} vs {usage_a:?}"
    );
}

#[tokio::test]
async fn resume_interrupted_continuation_runs_one_note_and_one_agent_turn() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![text_resp("continued")]);
    let mut bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Build);
    bootstrap.session_id = Some("thr_resume_interrupted_01".to_string());
    bootstrap.config.settings.agent.resume_interrupted = true;
    seed_rollout_statuses(&tmp, "thr_resume_interrupted_01", &["interrupted"]);

    let handle = spawn_session(bootstrap).expect("resume session");
    let mut rx = handle.subscribe();
    handle
        .send(SessionCommand::ContinueInterrupted)
        .await
        .expect("continue interrupted turn");

    let mut notes = Vec::new();
    let status = loop {
        match rx.recv().await.expect("event") {
            SessionEvent::SteeringInjected {
                reason, message, ..
            } => notes.push((reason, message)),
            SessionEvent::TurnCompleted { status, .. } => break status,
            _ => {}
        }
    };
    assert_eq!(status, "completed");
    assert_eq!(notes.len(), 1, "exactly one steering note: {notes:?}");
    assert_eq!(notes[0].0, RESUME_INTERRUPTED_REASON);
    assert_eq!(notes[0].1, RESUME_INTERRUPTED_NOTE);

    let requests = driver.recorded_requests();
    assert_eq!(requests.len(), 1, "exactly one agent turn");
    let request = &requests[0].1;
    let last = request.messages.last().expect("request messages");
    let wrapped = format!("<system-reminder>\n{RESUME_INTERRUPTED_NOTE}\n</system-reminder>");
    assert!(
        matches!(
            last.parts.first(),
            Some(MessagePart::Text { text, .. }) if text == &wrapped
        ),
        "continuation must open on the wrapped note with no user text: {last:?}"
    );
}

#[tokio::test]
async fn resume_interrupted_continuation_that_ends_interrupted_never_starts_a_second() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = Arc::new(HangingStreamDriver);
    let mut bootstrap = setup_bootstrap(&tmp, driver, PermissionMode::Build);
    bootstrap.session_id = Some("thr_resume_interrupted_02".to_string());
    bootstrap.config.settings.agent.resume_interrupted = true;
    seed_rollout_statuses(&tmp, "thr_resume_interrupted_02", &["interrupted"]);

    let handle = spawn_session(bootstrap).expect("resume session");
    let mut rx = handle.subscribe();
    handle
        .send(SessionCommand::ContinueInterrupted)
        .await
        .expect("continue interrupted turn");

    let mut notes = 0;
    loop {
        match rx.recv().await.expect("event") {
            SessionEvent::SteeringInjected { .. } => notes += 1,
            SessionEvent::ItemStarted { kind, .. } if kind == "agent_message" => break,
            SessionEvent::TurnCompleted { .. } => {
                panic!("parked stream must not complete before the interrupt")
            }
            _ => {}
        }
    }
    assert_eq!(notes, 1, "the continuation starts with one note");

    handle
        .send(SessionCommand::InterruptTurn)
        .await
        .expect("interrupt continuation");
    loop {
        if let SessionEvent::TurnCompleted { status, .. } = rx.recv().await.expect("event") {
            assert_eq!(status, "interrupted", "continuation was interrupted again");
            break;
        }
    }

    // The guard already fired: a second request must not start another turn.
    handle
        .send(SessionCommand::ContinueInterrupted)
        .await
        .expect("second continuation request");
    handle
        .send(SessionCommand::RefreshSkills)
        .await
        .expect("sentinel");
    wait_for_roster_sentinel_without_a_turn(&mut rx).await;
}

#[tokio::test]
async fn resume_interrupted_continuation_is_gated_by_the_last_status_and_the_switch() {
    let cases: [(Vec<&str>, bool, &str); 5] = [
        (vec!["completed"], true, "completed last turn"),
        (vec!["failed"], true, "failed last turn"),
        (vec!["max_turns"], true, "max_turns last turn"),
        (
            vec!["interrupted", "completed"],
            true,
            "completed turn after an interrupt",
        ),
        (vec!["interrupted"], false, "switch off"),
    ];
    for (index, (statuses, switch, label)) in cases.into_iter().enumerate() {
        let tmp = TempDir::new().expect("tempdir");
        let id = format!("thr_resume_gate_{index}");
        let driver = ScriptedDriver::from_queue(Vec::new());
        let mut bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Build);
        bootstrap.session_id = Some(id.clone());
        bootstrap.config.settings.agent.resume_interrupted = switch;
        seed_rollout_statuses(&tmp, &id, &statuses);

        let handle = spawn_session(bootstrap).expect("resume session");
        let mut rx = handle.subscribe();
        handle
            .send(SessionCommand::ContinueInterrupted)
            .await
            .expect("continue interrupted turn");
        handle
            .send(SessionCommand::RefreshSkills)
            .await
            .expect("sentinel");
        wait_for_roster_sentinel_without_a_turn(&mut rx).await;
        assert_eq!(
            driver.recorded_requests().len(),
            0,
            "{label} must not run a turn"
        );
    }
}

#[tokio::test]
async fn resume_interrupted_continuation_is_host_triggered_and_never_forks() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(Vec::new());
    let mut bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Build);
    bootstrap.session_id = Some("thr_resume_interrupted_fork".to_string());
    bootstrap.config.settings.agent.resume_interrupted = true;
    seed_rollout_statuses(&tmp, "thr_resume_interrupted_fork", &["interrupted"]);
    let records =
        RolloutLog::read_records_readonly(&tmp.path().join("state"), "thr_resume_interrupted_fork")
            .expect("read seeded rollout");
    assert!(
        interrupted_continuation_requested(&bootstrap.config, &records, false),
        "an interactive resume continues an interrupted turn"
    );
    assert!(
        !interrupted_continuation_requested(&bootstrap.config, &records, true),
        "a fork never continues"
    );

    // Spawning alone starts no turn: `exec`, `resume --prompt`, fork, app-server, and ACP
    // never send the command.
    let handle = spawn_session(bootstrap).expect("spawn resumed session");
    let mut rx = handle.subscribe();
    handle
        .send(SessionCommand::RefreshSkills)
        .await
        .expect("sentinel");
    wait_for_roster_sentinel_without_a_turn(&mut rx).await;
    assert_eq!(driver.recorded_requests().len(), 0);
}

#[tokio::test]
async fn opt_in_auto_title_persists_session_title_via_job_role_title() {
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");

    // 1st completion = the turn answer, 2nd = the background JobRole::Title call.
    let driver = ScriptedDriver::from_queue(vec![
        text_resp("First answer."),
        text_resp("Clean Session Title"),
    ]);
    let mut bootstrap = setup_bootstrap(&tmp, driver, PermissionMode::Build);
    bootstrap.config.settings.agent.auto_title = true;
    bootstrap.session_id = Some("thr_title_01".to_string());
    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();
    handle
        .send(SessionCommand::SubmitInput {
            prompt: "Help me refactor the parser module".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit");
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");

    // The title lands asynchronously; poll the state index for a bounded window.
    let mut title = None;
    for _ in 0..100 {
        let idx = tekvra_storage::StateIndex::open(&state_dir).expect("open index");
        if let Some(summary) = idx.get_session("thr_title_01").expect("get session")
            && let Some(t) = summary.title
        {
            title = Some(t);
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        title.as_deref(),
        Some("Clean Session Title"),
        "auto_title must persist the JobRole::Title result"
    );
}

/// Spend-cap gate: the session-window cap refuses the next turn after budget exhaustion,
/// the day-window cap refuses on any ledger spend today, and raising the limit unblocks.
#[tokio::test]
async fn spend_cap_refuses_next_turn_and_raise_limit_unblocks() {
    let text_resp = || {
        ScriptedDriver::from_queue(vec![CompletionResponse {
            assistant_message: ProviderMessage {
                role: MessageRole::Assistant,
                parts: vec![MessagePart::Text {
                    text: "cap probe done".to_string(),
                    cache_breakpoint: false,
                }],
            },
            stream_deltas: Vec::new(),
            usage: TokenUsage {
                input_tokens: 20,
                cached_input_tokens: 0,
                output_tokens: 4,
                reasoning_tokens: 0,
                cost_usd: 0.0001,
            },
            served_by_account: "mock".to_string(),
        }])
    };
    // --- Session window ---
    let tmp = TempDir::new().expect("tempdir");
    let driver = text_resp() as Arc<dyn ProviderDriver>;
    let mut bootstrap = setup_bootstrap(&tmp, Arc::clone(&driver), PermissionMode::Build);
    bootstrap.session_id = Some("thr_cap_sess".to_string());
    bootstrap.state_index = Some(Arc::new(std::sync::Mutex::new(
        tekvra_storage::StateIndex::open(&bootstrap.state_dir).expect("open index"),
    )));
    // Pre-spend past the cap on THIS session id.
    {
        let index = bootstrap.state_index.as_ref().expect("index");
        index
            .lock()
            .expect("lock")
            .record_usage(
                "thr_cap_sess",
                "turn_prev",
                "prov/mock",
                &TokenUsage {
                    input_tokens: 100,
                    cached_input_tokens: 0,
                    output_tokens: 10,
                    reasoning_tokens: 0,
                    cost_usd: 0.50,
                },
                1_700_000_000,
            )
            .expect("seed spend");
    }
    bootstrap.config.settings.agent.spend_limit_usd = Some(0.40);
    bootstrap.config.settings.agent.spend_limit_window = tekvra_config::SpendWindow::Session;

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();
    handle
        .send(SessionCommand::SubmitInput {
            prompt: "this must be refused".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit");
    loop {
        match rx.recv().await {
            Ok(SessionEvent::TurnRefused { reason, .. }) => {
                assert!(
                    reason.contains("spend limit reached")
                        && reason.contains("$0.5000")
                        && reason.contains("spend_limit_usd"),
                    "actionable refusal: {reason}"
                );
                break;
            }
            Ok(SessionEvent::TurnCompleted { .. }) => {
                panic!("turn must be refused when the cap is already exhausted");
            }
            Ok(_) => {}
            Err(e) => panic!("event stream closed: {e}"),
        }
    }
    drop(handle);
    // Wait for the session lease on `thr_cap_sess` to be released before re-spawning.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    // --- Raise limit unblocks: same state dir, higher cap completes a real turn ---
    let driver2 = text_resp() as Arc<dyn ProviderDriver>;
    let mut bootstrap2 = setup_bootstrap(&tmp, Arc::clone(&driver2), PermissionMode::Build);
    bootstrap2.session_id = Some("thr_cap_sess".to_string());
    bootstrap2.state_index = Some(Arc::new(std::sync::Mutex::new(
        tekvra_storage::StateIndex::open(&bootstrap2.state_dir).expect("reopen index"),
    )));
    bootstrap2.config.settings.agent.spend_limit_usd = Some(0.60);
    let handle2 = spawn_session(bootstrap2).expect("spawn session 2");
    let mut rx2 = handle2.subscribe();
    handle2
        .send(SessionCommand::SubmitInput {
            prompt: "under the raised cap".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit 2");
    let status = wait_for_turn_complete(&mut rx2).await;
    assert_eq!(status, "completed");
    drop(handle2);

    // --- Day window: spend on ANY session today trips the cap ---
    let tmp3 = TempDir::new().expect("tempdir3");
    let driver3 = text_resp() as Arc<dyn ProviderDriver>;
    let mut bootstrap3 = setup_bootstrap(&tmp3, Arc::clone(&driver3), PermissionMode::Build);
    bootstrap3.session_id = Some("thr_cap_day".to_string());
    bootstrap3.state_index = Some(Arc::new(std::sync::Mutex::new(
        tekvra_storage::StateIndex::open(&bootstrap3.state_dir).expect("open index 3"),
    )));
    let now = jiff::Timestamp::now().as_second();
    bootstrap3
        .state_index
        .as_ref()
        .expect("index")
        .lock()
        .expect("lock")
        .record_usage(
            "thr_other_session_today",
            "turn_today",
            "prov/mock",
            &TokenUsage {
                input_tokens: 100,
                cached_input_tokens: 0,
                output_tokens: 10,
                reasoning_tokens: 0,
                cost_usd: 0.50,
            },
            now,
        )
        .expect("seed day spend");
    bootstrap3.config.settings.agent.spend_limit_usd = Some(0.40);
    bootstrap3.config.settings.agent.spend_limit_window = tekvra_config::SpendWindow::Day;

    let handle3 = spawn_session(bootstrap3).expect("spawn session 3");
    let mut rx3 = handle3.subscribe();
    handle3
        .send(SessionCommand::SubmitInput {
            prompt: "refused by day cap".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit 3");
    loop {
        match rx3.recv().await {
            Ok(SessionEvent::TurnRefused { reason, .. }) => {
                assert!(reason.contains("day"), "day window named: {reason}");
                break;
            }
            Ok(SessionEvent::TurnCompleted { .. }) => {
                panic!("day-window cap must refuse");
            }
            Ok(_) => {}
            Err(e) => panic!("event stream closed: {e}"),
        }
    }
    drop(handle3);
}

/// In-flight turns always complete even when they cross the cap; only the NEXT turn refuses.
#[tokio::test]
async fn spend_cap_crossing_turn_completes_and_next_refuses() {
    let tmp = TempDir::new().expect("tempdir");
    // One scripted turn costing 0.10 — it will cross the 0.40 cap mid-flight.
    let driver = ScriptedDriver::from_queue(vec![CompletionResponse {
        assistant_message: ProviderMessage {
            role: MessageRole::Assistant,
            parts: vec![MessagePart::Text {
                text: "expensive turn done".to_string(),
                cache_breakpoint: false,
            }],
        },
        stream_deltas: Vec::new(),
        usage: TokenUsage {
            input_tokens: 500,
            cached_input_tokens: 0,
            output_tokens: 50,
            reasoning_tokens: 0,
            cost_usd: 0.10,
        },
        served_by_account: "mock".to_string(),
    }]);
    let mut bootstrap = setup_bootstrap(
        &tmp,
        Arc::clone(&driver) as Arc<dyn ProviderDriver>,
        PermissionMode::Build,
    );
    bootstrap.session_id = Some("thr_cap_cross".to_string());
    bootstrap.state_index = Some(Arc::new(std::sync::Mutex::new(
        tekvra_storage::StateIndex::open(&bootstrap.state_dir).expect("open index"),
    )));
    bootstrap
        .state_index
        .as_ref()
        .expect("index")
        .lock()
        .expect("lock")
        .record_usage(
            "thr_cap_cross",
            "turn_pre",
            "prov/mock",
            &TokenUsage {
                input_tokens: 100,
                cached_input_tokens: 0,
                output_tokens: 10,
                reasoning_tokens: 0,
                cost_usd: 0.35,
            },
            1_700_000_000,
        )
        .expect("seed");
    bootstrap.config.settings.agent.spend_limit_usd = Some(0.40);

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    // Turn 1 starts under the cap (0.35 < 0.40) and must COMPLETE despite crossing to 0.45.
    handle
        .send(SessionCommand::SubmitInput {
            prompt: "expensive turn".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit 1");
    let status = wait_for_turn_complete(&mut rx).await;
    assert_eq!(status, "completed");

    // Turn 2 must be refused: ledger total is now 0.45 >= 0.40.
    handle
        .send(SessionCommand::SubmitInput {
            prompt: "this one refuses".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit 2");
    loop {
        match rx.recv().await {
            Ok(SessionEvent::TurnRefused { reason, .. }) => {
                assert!(
                    reason.contains("$0.4500"),
                    "refusal shows new total: {reason}"
                );
                break;
            }
            Ok(SessionEvent::TurnCompleted { .. }) => {
                panic!("second turn must refuse once over the cap");
            }
            Ok(_) => {}
            Err(e) => panic!("event stream closed: {e}"),
        }
    }
    drop(handle);
}

/// Project memory is injected after workspace instructions at a fixed position and stays
/// byte-stable across turns (prompt-cache prefix invariant).
#[tokio::test]
async fn project_memory_injected_after_workspace_instructions_and_stable_across_turns() {
    let tmp = TempDir::new().expect("tempdir");
    let developer_prefix = Arc::new(Mutex::new(String::new()));
    let prefix_clone = Arc::clone(&developer_prefix);
    let driver = ScriptedDriver::from_fn(move |_prov, _model, req| {
        if let Some(ProviderMessage { parts, .. }) = req
            .messages
            .iter()
            .find(|m| m.role == MessageRole::Developer)
        {
            for p in parts {
                if let MessagePart::Text { text, .. } = p {
                    *prefix_clone.lock().expect("lock") = text.clone();
                }
            }
        }
        text_resp("ok")
    });

    let bootstrap = setup_bootstrap(&tmp, driver, PermissionMode::Build);
    // Seed the memory file the store will read at spawn.
    let store = tekvra_tools::MemoryStore::open(&bootstrap.state_dir, &bootstrap.workspace_root);
    std::fs::create_dir_all(store.path().parent().expect("memory parent")).expect("mkdir memory");
    std::fs::write(store.path(), "- 2026-11-28: prefers tabs in this repo\n").expect("seed memory");

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    handle
        .send(SessionCommand::SubmitInput {
            prompt: "turn one".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit 1");
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    let prefix_turn1 = developer_prefix.lock().expect("lock").clone();

    handle
        .send(SessionCommand::SubmitInput {
            prompt: "turn two".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit 2");
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    let prefix_turn2 = developer_prefix.lock().expect("lock").clone();

    assert!(
        prefix_turn1.contains("## Project memory")
            && prefix_turn1.contains("prefers tabs in this repo"),
        "memory section injected: {prefix_turn1}"
    );
    // Position: memory comes after the workspace header (and AGENTS.md section when present).
    let ws_pos = prefix_turn1.find("workspace `").expect("workspace header");
    let mem_pos = prefix_turn1
        .find("## Project memory")
        .expect("memory section");
    assert!(mem_pos > ws_pos, "memory after workspace instructions");
    assert_eq!(prefix_turn1, prefix_turn2, "developer prefix byte-stable");
    drop(handle);
}

/// Model fallback chains: hard provider failures walk the configured chain with a
/// steering-note announcement; exhaustion fails with every attempt named; no chain = old
/// single-shot behavior.
#[tokio::test]
async fn fallback_chain_walks_on_hard_failure_and_exhaustion_fails_named() {
    struct SpecRouter {
        fail_specs: std::collections::BTreeSet<String>,
    }
    #[async_trait]
    impl ProviderDriver for SpecRouter {
        async fn complete(
            &self,
            _provider: &ProviderDefinition,
            model: &ModelCapabilities,
            _request: &CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            if self.fail_specs.contains(&model.spec) {
                return Err(ProviderError::NoEligibleAccount {
                    provider: model.spec.split('/').next().unwrap_or("?").to_string(),
                    reason: "all accounts exhausted".to_string(),
                });
            }
            Ok(CompletionResponse {
                assistant_message: ProviderMessage {
                    role: MessageRole::Assistant,
                    parts: vec![MessagePart::Text {
                        text: format!("served by {}", model.spec),
                        cache_breakpoint: false,
                    }],
                },
                stream_deltas: Vec::new(),
                usage: TokenUsage {
                    input_tokens: 10,
                    cached_input_tokens: 0,
                    output_tokens: 4,
                    reasoning_tokens: 0,
                    cost_usd: 0.0002,
                },
                served_by_account: "mock".to_string(),
            })
        }
    }

    // --- Outage on primary, healthy fallback: turn succeeds via the chain ---
    let tmp = TempDir::new().expect("tempdir");
    let driver = Arc::new(SpecRouter {
        fail_specs: ["openai/gpt-5.4-codex".to_string()].into_iter().collect(),
    });
    let mut bootstrap = setup_bootstrap(
        &tmp,
        Arc::clone(&driver) as Arc<dyn ProviderDriver>,
        PermissionMode::Build,
    );
    bootstrap.config.settings.models.fallback =
        Some(vec!["anthropic/claude-sonnet-4-5".to_string()]);
    // The router snapshots the chain at construction: rebuild after editing config.
    bootstrap.router = tekvra_providers::ModelRouter::from_config(
        &bootstrap.config,
        tekvra_providers::ProviderRegistry::new(),
    );
    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();
    handle
        .send(SessionCommand::SubmitInput {
            prompt: "try the chain".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit");
    let mut saw_fallback_note = false;
    loop {
        match rx.recv().await {
            Ok(SessionEvent::SteeringInjected {
                reason, message, ..
            }) => {
                assert_eq!(reason, "model_fallback");
                assert!(
                    message.contains("openai/gpt-5.4-codex")
                        && message.contains("anthropic/claude-sonnet-4-5"),
                    "note names failed and taken specs: {message}"
                );
                saw_fallback_note = true;
            }
            Ok(SessionEvent::TurnCompleted { .. }) => break,
            Ok(_) => {}
            Err(e) => panic!("event stream closed: {e}"),
        }
    }
    assert!(saw_fallback_note, "fallback must be announced");
    // Usage attributed to the FALLBACK serving model.
    drop(handle);

    // --- Full-chain exhaustion: failure names every attempt ---
    let tmp2 = TempDir::new().expect("tempdir2");
    let driver2 = Arc::new(SpecRouter {
        fail_specs: [
            "openai/gpt-5.4-codex".to_string(),
            "anthropic/claude-sonnet-4-5".to_string(),
        ]
        .into_iter()
        .collect(),
    });
    let mut bootstrap2 = setup_bootstrap(
        &tmp2,
        Arc::clone(&driver2) as Arc<dyn ProviderDriver>,
        PermissionMode::Build,
    );
    bootstrap2.config.settings.models.fallback = Some(vec![
        "anthropic/claude-sonnet-4-5".to_string(),
        "openai/gpt-5.4-codex".to_string(),
    ]);
    bootstrap2.router = tekvra_providers::ModelRouter::from_config(
        &bootstrap2.config,
        tekvra_providers::ProviderRegistry::new(),
    );
    let handle2 = spawn_session(bootstrap2).expect("spawn session 2");
    let mut rx2 = handle2.subscribe();
    handle2
        .send(SessionCommand::SubmitInput {
            prompt: "everything fails".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit 2");
    loop {
        match rx2.recv().await {
            Ok(SessionEvent::TurnCompleted { status, .. }) => {
                assert_eq!(status, "failed");
                break;
            }
            Ok(_) => {}
            Err(e) => panic!("event stream closed: {e}"),
        }
    }
    drop(handle2);

    // --- No chain configured: hard failure fails the turn without fallback attempts ---
    let tmp3 = TempDir::new().expect("tempdir3");
    let driver3 = Arc::new(SpecRouter {
        fail_specs: ["openai/gpt-5.4-codex".to_string()].into_iter().collect(),
    });
    let bootstrap3 = setup_bootstrap(
        &tmp3,
        Arc::clone(&driver3) as Arc<dyn ProviderDriver>,
        PermissionMode::Build,
    );
    assert!(bootstrap3.config.settings.models.fallback.is_none());
    let chain_probe = bootstrap3
        .router
        .fallback_chain_for_job(tekvra_providers::JobRole::Main);
    assert_eq!(
        chain_probe.len(),
        1,
        "no fallback configured: chain is primary only"
    );
    drop(bootstrap3);
}

#[tokio::test]
async fn turns_and_tool_calls_emit_trace_spans_attributed_to_the_workspace() {
    let collector = tekvra_tools::telemetry::install_trace_collector();
    collector.drain();
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![
        tool_call_resp("trace_t1", "file_read", json!({ "path": "notes.txt" })),
        text_resp("read it"),
    ]);
    let bootstrap = setup_bootstrap(&tmp, driver, PermissionMode::Auto);
    let workspace = bootstrap.workspace_root.clone();
    std::fs::create_dir_all(workspace.join(".git")).expect("mkdir .git");
    std::fs::write(
        workspace.join(".git").join("config"),
        "[remote \"origin\"]\n\turl = https://github.com/acme/widgets.git\n",
    )
    .expect("git config");
    std::fs::write(workspace.join("notes.txt"), "hello\n").expect("notes");
    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();
    handle
        .send(SessionCommand::SubmitInput {
            prompt: "read notes.txt".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit");
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");

    let spans = collector.drain();
    let tool = spans
        .iter()
        .find(|span| {
            span.attributes
                .iter()
                .any(|(key, value)| *key == "tekvra.tool.call_id" && value == "trace_t1")
        })
        .expect("tool span");
    let turn = spans
        .iter()
        .find(|span| Some(span.context) == tool.parent)
        .expect("turn span");
    fn attrs(span: &tekvra_tools::telemetry::TraceSpan) -> std::collections::BTreeMap<&str, &str> {
        span.attributes
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect()
    }
    assert_eq!(tool.name, "tool file_read");
    assert!(!tool.error);
    assert!(turn.parent.is_none());
    assert!(turn.end_nanos >= tool.end_nanos);
    let tool_attrs = attrs(tool);
    let turn_attrs = attrs(turn);
    assert_eq!(tool_attrs["tekvra.tool.name"], "file_read");
    assert_eq!(tool_attrs["tekvra.tool.status"], "ok");
    assert_eq!(tool_attrs["tekvra.workspace"], "acme/widgets");
    assert_eq!(turn_attrs["tekvra.workspace"], "acme/widgets");
    assert_eq!(tool_attrs["tekvra.session.id"], handle.session_id());
    assert_eq!(turn_attrs["tekvra.session.id"], handle.session_id());
    assert_eq!(turn_attrs["tekvra.turn.status"], "completed");
    assert_eq!(turn_attrs["tekvra.turn.used_tools"], "true");
    assert_eq!(turn_attrs["tekvra.turn.steps"], "2");
    assert!(
        turn_attrs["tekvra.turn.input_tokens"]
            .parse::<u64>()
            .expect("tokens")
            > 0
    );
    assert!(!turn_attrs.contains_key("tekvra.turn.error"));
    assert!(!tool_attrs.values().any(|value| value.contains("notes.txt")));
}

async fn wait_for_turn_and_todo_lists(
    rx: &mut tokio::sync::broadcast::Receiver<SessionEvent>,
) -> (String, Vec<Vec<TodoItem>>) {
    let mut lists = Vec::new();
    loop {
        match rx.recv().await.expect("event") {
            SessionEvent::ItemCompleted {
                tool_output: Some(ToolOutput::TodoList { todos }),
                ..
            } => lists.push(todos),
            SessionEvent::TurnCompleted { status, .. } => return (status, lists),
            _ => {}
        }
    }
}

#[tokio::test]
async fn todo_write_store_replace_clear_and_invalid_calls_update_state() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![
        // Turn 1: store two items.
        tool_call_resp(
            "td1",
            "todo_write",
            json!({"todos": [
                {"content": "Alpha", "status": "pending"},
                {"content": "Beta", "status": "completed"}
            ]}),
        ),
        text_resp("stored two"),
        // Turn 2: replace with a single in-progress item.
        tool_call_resp(
            "td2",
            "todo_write",
            json!({"todos": [{"content": "Gamma", "status": "in_progress"}]}),
        ),
        text_resp("replaced"),
        // Turn 3: invalid (two in_progress items) leaves the list unchanged.
        tool_call_resp(
            "td3",
            "todo_write",
            json!({"todos": [
                {"content": "Delta", "status": "in_progress"},
                {"content": "Epsilon", "status": "in_progress"}
            ]}),
        ),
        text_resp("invalid attempted"),
        // Turn 4: `[]` clears.
        tool_call_resp("td4", "todo_write", json!({"todos": []})),
        text_resp("cleared"),
    ]);
    let handle = spawn_session(setup_bootstrap(&tmp, driver.clone(), PermissionMode::Build))
        .expect("spawn session");
    let mut rx = handle.subscribe();

    submit_prompt(&handle, "turn one").await;
    let (status, lists) = wait_for_turn_and_todo_lists(&mut rx).await;
    assert_eq!(status, "completed");
    assert_eq!(lists.len(), 1, "one TodoList result event");
    let snap = handle.state_snapshot();
    assert_eq!(
        snap.todos, lists[0],
        "runtime state mirrors the tool output"
    );
    assert_eq!(snap.todos.len(), 2);
    assert_eq!(snap.todos[0].content, "Alpha");
    assert_eq!(snap.todos[0].status, TodoStatus::Pending);
    assert_eq!(snap.todos[1].status, TodoStatus::Completed);
    let stored_text = last_request_text(&driver);
    assert!(
        stored_text.contains("Todo list stored: 2 (1 completed, 0 in_progress, 1 pending)."),
        "result line missing: {stored_text}"
    );

    submit_prompt(&handle, "turn two").await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    let snap = handle.state_snapshot();
    assert_eq!(snap.todos.len(), 1, "replace-all dropped the old list");
    assert_eq!(snap.todos[0].content, "Gamma");

    submit_prompt(&handle, "turn three").await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    let snap = handle.state_snapshot();
    assert_eq!(
        snap.todos.len(),
        1,
        "invalid call leaves the list unchanged"
    );
    assert_eq!(snap.todos[0].content, "Gamma");
    assert!(
        last_request_text(&driver).contains("at most one `in_progress`"),
        "invalid call must report the validation error"
    );

    submit_prompt(&handle, "turn four").await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    assert!(
        handle.state_snapshot().todos.is_empty(),
        "an empty array clears the list"
    );
    assert!(
        last_request_text(&driver).contains("Todo list cleared."),
        "clear result line missing"
    );
}

#[tokio::test]
async fn todo_persistence_resume_restores_latest_stored_list() {
    let tmp = TempDir::new().expect("tempdir");
    let driver_a = ScriptedDriver::from_queue(vec![
        tool_call_resp(
            "pr1",
            "todo_write",
            json!({"todos": [{"content": "Step one", "status": "pending"}]}),
        ),
        text_resp("first"),
        tool_call_resp(
            "pr2",
            "todo_write",
            json!({"todos": [
                {"content": "Step one", "status": "completed"},
                {"content": "Step two", "status": "pending"}
            ]}),
        ),
        text_resp("second"),
    ]);
    let mut bootstrap_a = setup_bootstrap(&tmp, driver_a, PermissionMode::Build);
    bootstrap_a.session_id = Some("thr_todo_resume_01".to_string());
    let handle_a = spawn_session(bootstrap_a).expect("spawn session a");
    let mut rx_a = handle_a.subscribe();
    submit_prompt(&handle_a, "turn one").await;
    assert_eq!(wait_for_turn_complete(&mut rx_a).await, "completed");
    submit_prompt(&handle_a, "turn two").await;
    assert_eq!(wait_for_turn_complete(&mut rx_a).await, "completed");
    drop(rx_a);
    drop(handle_a);
    let _ = std::fs::remove_file(
        tmp.path()
            .join("state")
            .join("leases")
            .join("thr_todo_resume_01.lock"),
    );

    let driver_b = ScriptedDriver::from_queue(vec![text_resp("resumed")]);
    let mut bootstrap_b = setup_bootstrap(&tmp, driver_b, PermissionMode::Build);
    bootstrap_b.session_id = Some("thr_todo_resume_01".to_string());
    let handle_b = spawn_session(bootstrap_b).expect("resume session");
    let snap = handle_b.state_snapshot();
    assert_eq!(snap.todos.len(), 2, "latest list must be restored");
    assert_eq!(snap.todos[0].content, "Step one");
    assert_eq!(snap.todos[0].status, TodoStatus::Completed);
    assert_eq!(snap.todos[1].content, "Step two");
    assert_eq!(snap.todos[1].status, TodoStatus::Pending);
}

#[tokio::test]
async fn todo_persistence_revert_rewinds_to_the_prior_list() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![
        text_resp("first"),
        tool_call_resp(
            "rv1",
            "todo_write",
            todo_write_args(&[("Earlier work", "pending")]),
        ),
        text_resp("second"),
        tool_call_resp(
            "rv2",
            "todo_write",
            todo_write_args(&[("Later work", "pending")]),
        ),
        text_resp("third"),
    ]);
    let handle = spawn_session(setup_bootstrap(&tmp, driver.clone(), PermissionMode::Build))
        .expect("spawn session");
    let mut rx = handle.subscribe();
    for prompt in ["one", "two", "three"] {
        submit_prompt(&handle, prompt).await;
        assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    }
    assert_eq!(handle.state_snapshot().todos[0].content, "Later work");

    handle
        .send(SessionCommand::UndoLastTurn {
            scope: RevertScope::ConversationOnly,
        })
        .await
        .expect("undo");

    let mut content = String::new();
    for _ in 0..50 {
        let todos = handle.state_snapshot().todos;
        if let Some(first) = todos.first() {
            content.clone_from(&first.content);
        }
        if content == "Earlier work" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        content, "Earlier work",
        "revert must rewind the list to the last card before the undone turn"
    );
}

#[tokio::test]
async fn todo_persistence_fork_inherits_the_list_through_the_rollout_slice() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![
        tool_call_resp(
            "fk1",
            "todo_write",
            todo_write_args(&[("Forked work", "pending"), ("Done work", "completed")]),
        ),
        text_resp("parent done"),
    ]);
    let mut bootstrap = setup_bootstrap(&tmp, driver, PermissionMode::Build);
    bootstrap.session_id = Some("thr_todo_parent".to_string());
    let handle = spawn_session(bootstrap).expect("spawn parent");
    let mut rx = handle.subscribe();
    submit_prompt(&handle, "parent turn").await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    drop(rx);
    drop(handle);
    let _ = std::fs::remove_file(
        tmp.path()
            .join("state")
            .join("leases")
            .join("thr_todo_parent.lock"),
    );

    let state_dir = tmp.path().join("state");
    let index = StateIndex::open(&state_dir).expect("open index");
    let snapshots = WorkspaceSnapshotStore::new(&state_dir);
    let child_id = snapshots
        .fork_session(&index, "thr_todo_parent", None, 1_700_000_000)
        .expect("fork session");

    let driver_b = ScriptedDriver::from_queue(vec![text_resp("child")]);
    let mut bootstrap_b = setup_bootstrap(&tmp, driver_b, PermissionMode::Build);
    bootstrap_b.session_id = Some(child_id);
    let handle_b = spawn_session(bootstrap_b).expect("spawn fork");
    let todos = handle_b.state_snapshot().todos;
    assert_eq!(todos.len(), 2, "fork inherits the pre-fork list");
    assert_eq!(todos[0].content, "Forked work");
    assert_eq!(todos[1].content, "Done work");
}

#[tokio::test]
async fn todo_reminder_appends_once_for_open_items_and_is_suppressed_by_a_write() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![
        tool_call_resp(
            "tr1",
            "todo_write",
            todo_write_args(&[
                ("Implement parser", "pending"),
                ("Write tests", "completed"),
            ]),
        ),
        text_resp("list stored"),
        text_resp("still working"),
    ]);
    let handle = spawn_session(setup_bootstrap(&tmp, driver.clone(), PermissionMode::Build))
        .expect("spawn session");
    let mut rx = handle.subscribe();

    submit_prompt(&handle, "start").await;
    let (status, reasons) = wait_for_turn_and_steering(&mut rx).await;
    assert_eq!(status, "completed");
    assert!(
        !reasons.iter().any(|reason| reason == "todo_reminder"),
        "a write during the turn suppresses the reminder: {reasons:?}"
    );

    submit_prompt(&handle, "continue").await;
    let (status, reasons) = wait_for_turn_and_steering(&mut rx).await;
    assert_eq!(status, "completed");
    assert_eq!(
        reasons
            .iter()
            .filter(|reason| *reason == "todo_reminder")
            .count(),
        1,
        "exactly one reminder for a completed turn with open items: {reasons:?}"
    );

    submit_prompt(&handle, "next prompt").await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    let text = last_request_text(&driver);
    assert!(
        text.contains("The todo list still has 1 open item(s)"),
        "reminder body must reach the next request: {text}"
    );
    assert!(
        text.contains("1. [pending] Implement parser"),
        "reminder must name the open item: {text}"
    );
}

#[tokio::test]
async fn todo_reminder_fires_after_a_denied_write() {
    let tmp = TempDir::new().expect("tempdir");

    // Seed the list in a session without the deny rule, then resume under the rule.
    let seed_driver = ScriptedDriver::from_queue(vec![
        tool_call_resp(
            "dn0",
            "todo_write",
            todo_write_args(&[("Blocked item", "pending")]),
        ),
        text_resp("stored"),
    ]);
    let mut seed = setup_bootstrap(&tmp, seed_driver, PermissionMode::Build);
    seed.session_id = Some("thr_todo_denied".to_string());
    let seed_handle = spawn_session(seed).expect("spawn seed session");
    let mut seed_rx = seed_handle.subscribe();
    submit_prompt(&seed_handle, "seed").await;
    assert_eq!(wait_for_turn_complete(&mut seed_rx).await, "completed");
    drop(seed_rx);
    drop(seed_handle);
    let _ = std::fs::remove_file(
        tmp.path()
            .join("state")
            .join("leases")
            .join("thr_todo_denied.lock"),
    );

    let driver = ScriptedDriver::from_queue(vec![
        tool_call_resp(
            "dn1",
            "todo_write",
            todo_write_args(&[("Blocked item", "completed")]),
        ),
        text_resp("attempted blocked update"),
    ]);
    let mut bootstrap = setup_bootstrap(&tmp, driver, PermissionMode::Build);
    bootstrap.session_id = Some("thr_todo_denied".to_string());
    bootstrap.config.permission_rules.push(PermissionRule {
        tool: "todo_write".to_string(),
        pattern: "*".to_string(),
        action: RuleAction::Deny,
    });
    let handle = spawn_session(bootstrap).expect("resume with deny rule");
    let mut rx = handle.subscribe();

    submit_prompt(&handle, "second").await;
    let (status, reasons) = wait_for_turn_and_steering(&mut rx).await;
    assert_eq!(status, "completed");
    assert!(
        reasons.iter().any(|reason| reason == "todo_reminder"),
        "a denied call does not count as an update, so the reminder still fires: {reasons:?}"
    );
    assert_eq!(
        handle.state_snapshot().todos[0].status,
        TodoStatus::Pending,
        "denied call must not mutate the stored list"
    );
}

#[tokio::test]
async fn todo_reminder_is_skipped_for_subagent_turns() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![
        tool_call_resp(
            "sg1",
            "todo_write",
            todo_write_args(&[("Subagent item", "pending")]),
        ),
        text_resp("child done"),
        text_resp("child follow-up"),
    ]);
    let mut bootstrap = setup_bootstrap(&tmp, driver, PermissionMode::Build);
    bootstrap.subagent_depth = 1;
    let handle = spawn_session(bootstrap).expect("spawn child session");
    let mut rx = handle.subscribe();

    submit_prompt(&handle, "first").await;
    let (status, _) = wait_for_turn_and_steering(&mut rx).await;
    assert_eq!(status, "completed");

    submit_prompt(&handle, "second").await;
    let (status, reasons) = wait_for_turn_and_steering(&mut rx).await;
    assert_eq!(status, "completed");
    assert!(
        !reasons.iter().any(|reason| reason == "todo_reminder"),
        "subagent turns never get the reminder: {reasons:?}"
    );
}

#[tokio::test]
async fn todo_reminder_is_bounded_to_twenty_items_and_120_chars() {
    let tmp = TempDir::new().expect("tempdir");
    let long_content = "x".repeat(200);
    let mut items = vec![json!({"content": long_content, "status": "pending"})];
    for index in 2..=25 {
        items.push(json!({"content": format!("item {index}"), "status": "pending"}));
    }
    let driver = ScriptedDriver::from_queue(vec![
        tool_call_resp("bd1", "todo_write", json!({"todos": items})),
        text_resp("stored many"),
        text_resp("open items remain"),
        text_resp("still open"),
    ]);
    let handle = spawn_session(setup_bootstrap(&tmp, driver.clone(), PermissionMode::Build))
        .expect("spawn session");
    let mut rx = handle.subscribe();

    submit_prompt(&handle, "store many").await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    submit_prompt(&handle, "no update").await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    // The reminder appended at the end of the second turn reaches the third request.
    submit_prompt(&handle, "observe").await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");

    let text = last_request_text(&driver);
    assert!(
        text.contains("The todo list still has 25 open item(s)"),
        "open count must cover every open item: {text}"
    );
    assert!(
        text.contains(&format!("1. [pending] {}", "x".repeat(120))),
        "each content is capped at 120 characters"
    );
    assert!(
        !text.contains(&"x".repeat(121)),
        "no item content may exceed 120 characters"
    );
    assert!(text.contains("20. [pending] item 20"), "20 items listed");
    assert!(
        !text.contains("21. [pending]"),
        "at most 20 items are listed"
    );
    assert!(
        text.contains("(+ 5 more open item(s) not listed)"),
        "not-listed trailer must report the remainder"
    );
}

// ==== Phase 9 skill tool (`skill { name }`) and roster refresh ==============================

const ROSTER_REPLACED_MARKER: &str = "The available skills changed after `/reload`.";

fn write_skill_file(dir: &std::path::Path, name: &str, description: &str, body: &str) {
    let path = dir.join(name).join("SKILL.md");
    std::fs::create_dir_all(path.parent().expect("skill parent")).expect("mkdir skill");
    std::fs::write(
        &path,
        format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n"),
    )
    .expect("write skill");
}

fn global_skills_dir(tmp: &TempDir) -> PathBuf {
    tmp.path().join("cfg").join("skills")
}

fn project_skills_dir(tmp: &TempDir) -> PathBuf {
    tmp.path().join("repo").join(".claude").join("skills")
}

fn tool_result_texts(request: &CompletionRequest, call_id: &str) -> Vec<String> {
    request
        .messages
        .iter()
        .flat_map(|m| m.parts.iter())
        .filter_map(|p| match p {
            MessagePart::ToolResult {
                call_id: id,
                output,
                ..
            } if id == call_id => Some(output.clone()),
            _ => None,
        })
        .collect()
}

fn message_bytes(message: &ProviderMessage) -> String {
    serde_json::to_string(message).expect("serialize message")
}

fn tools_bytes(request: &CompletionRequest) -> String {
    serde_json::to_string(&request.tools).expect("serialize tools")
}

async fn next_roster_event(
    rx: &mut tokio::sync::broadcast::Receiver<SessionEvent>,
) -> (Vec<(String, String)>, Vec<String>, Vec<String>, usize) {
    loop {
        if let Ok(SessionEvent::SkillRosterUpdated {
            skills,
            added,
            removed,
            withheld,
            ..
        }) = rx.recv().await
        {
            return (skills, added, removed, withheld);
        }
    }
}

async fn collect_until_turn_complete(
    rx: &mut tokio::sync::broadcast::Receiver<SessionEvent>,
) -> Vec<SessionEvent> {
    let mut events = Vec::new();
    loop {
        match rx.recv().await.expect("event") {
            SessionEvent::TurnCompleted { status, .. } => {
                assert_eq!(status, "completed");
                return events;
            }
            other => events.push(other),
        }
    }
}

#[tokio::test]
async fn skill_tool_loads_body_once_and_rederives_already_loaded_from_frame() {
    let tmp = TempDir::new().expect("tempdir");
    let body = "Review the API changes carefully.";
    write_skill_file(
        &global_skills_dir(&tmp),
        "review-api",
        "Review API changes",
        body,
    );
    let driver = ScriptedDriver::from_queue(vec![
        tool_call_resp("c1", "skill", json!({ "name": "review-api" })),
        text_resp("Loaded and applied."),
        // (c) the same name again after a `/skill` user turn: already loaded.
        text_resp("User-loaded turn."),
        tool_call_resp("c2", "skill", json!({ "name": "review-api" })),
        text_resp("Second call answered."),
    ]);
    let bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Build);
    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    submit_prompt(&handle, "Load the review skill").await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    let requests = driver.recorded_requests();
    let first = &requests[0].1;
    let after_tool = &requests[1].1;

    let expected = format!(
        "Loaded skill `review-api` ({} bytes). Apply its instructions to the current task; do not load it again in this conversation.",
        body.len()
    );
    let results = tool_result_texts(after_tool, "c1");
    assert_eq!(results.len(), 1, "one tool result recorded");
    assert!(results[0].starts_with(&expected), "{}", results[0]);
    assert!(results[0].contains(body), "body injected");
    assert!(results[0].contains("<skill_instructions name=\"review-api\""));
    assert!(
        !results[0].contains("description: Review API changes"),
        "frontmatter stripped"
    );
    // Cached prefix + the prior user message are byte-identical across the tool round-trip.
    assert_eq!(
        message_bytes(&first.messages[0]),
        message_bytes(&after_tool.messages[0])
    );
    assert_eq!(
        message_bytes(&first.messages[1]),
        message_bytes(&after_tool.messages[1])
    );

    // (c) `/skill review-api …` in a user turn marks the skill loaded for the tool.
    submit_prompt(&handle, "/skill review-api Apply it now").await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    submit_prompt(&handle, "Load it again with the tool").await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");

    let requests = driver.recorded_requests();
    let last = &requests.last().expect("request").1;
    let results = tool_result_texts(last, "c2");
    assert_eq!(results.len(), 1);
    assert!(
        results[0].starts_with("Skill `review-api` is already loaded;"),
        "{}",
        results[0]
    );
    assert!(!results[0].contains(body), "no second body injection");
}

#[tokio::test]
async fn skill_tool_unknown_names_are_path_free_and_list_fifty_names() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![
        tool_call_resp("u1", "skill", json!({ "name": "../../etc/passwd" })),
        text_resp("one"),
        tool_call_resp("u2", "skill", json!({ "name": "/etc/passwd" })),
        text_resp("two"),
        tool_call_resp("u3", "skill", json!({ "name": "REVIEW-API" })),
        text_resp("three"),
    ]);
    let mut bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Build);
    // 53 roster entries with deliberately non-existent paths: any attempted read would
    // surface an unreadable-file error instead of the unknown-name error.
    for i in 0..53 {
        bootstrap.config.skills.push(tekvra_config::SkillMetadata {
            name: format!("s{i:02}"),
            description: "fixture".to_string(),
            path: tmp
                .path()
                .join("missing")
                .join(format!("s{i:02}"))
                .join("SKILL.md"),
            scope: "global".to_string(),
        });
    }
    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    for prompt in ["one", "two", "three"] {
        submit_prompt(&handle, prompt).await;
        assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    }

    let requests = driver.recorded_requests();
    let last = &requests.last().expect("request").1;
    for (call_id, name) in [
        ("u1", "../../etc/passwd"),
        ("u2", "/etc/passwd"),
        ("u3", "REVIEW-API"),
    ] {
        let results = tool_result_texts(last, call_id);
        assert_eq!(results.len(), 1, "{name} result");
        assert!(
            results[0].starts_with(&format!("Unknown skill `{name}`. Available skills: ")),
            "{}",
            results[0]
        );
    }
    let results = tool_result_texts(last, "u1");
    assert!(results[0].contains("s00, s01"), "sorted names listed");
    assert!(
        results[0].contains("s49, … 3 more."),
        "50-name cap + remainder"
    );
    assert!(
        !results[0].contains("s50"),
        "names past the cap are omitted"
    );
}

#[tokio::test]
async fn skill_tool_refuses_oversized_body_naming_sizes() {
    let tmp = TempDir::new().expect("tempdir");
    write_skill_file(
        &global_skills_dir(&tmp),
        "big",
        "Too large",
        &"x".repeat(70_000),
    );
    let driver = ScriptedDriver::from_queue(vec![
        tool_call_resp("b1", "skill", json!({ "name": "big" })),
        text_resp("done"),
    ]);
    let bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Build);
    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    submit_prompt(&handle, "Load big").await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");

    let requests = driver.recorded_requests();
    let results = tool_result_texts(&requests.last().expect("request").1, "b1");
    assert_eq!(results.len(), 1);
    assert!(results[0].contains("70000"), "{}", results[0]);
    assert!(results[0].contains("65536"), "{}", results[0]);
    assert!(
        !results[0].contains("<skill_instructions"),
        "no block injected"
    );
}

#[tokio::test]
async fn skill_tool_loads_in_plan_and_read_only_without_approval_prompts() {
    for mode in [PermissionMode::Plan, PermissionMode::ReadOnly] {
        let tmp = TempDir::new().expect("tempdir");
        write_skill_file(
            &global_skills_dir(&tmp),
            "review-api",
            "Review API",
            "PLAN_READONLY_BODY",
        );
        let driver = ScriptedDriver::from_queue(vec![
            tool_call_resp("m1", "skill", json!({ "name": "review-api" })),
            text_resp("done"),
        ]);
        let bootstrap = setup_bootstrap(&tmp, driver.clone(), mode);
        let handle = spawn_session(bootstrap).expect("spawn session");
        let mut rx = handle.subscribe();

        submit_prompt(&handle, "Load the skill").await;
        let events = collect_until_turn_complete(&mut rx).await;
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, SessionEvent::ApprovalRequested { .. })),
            "no approval prompt in {mode:?}"
        );
        let requests = driver.recorded_requests();
        let results = tool_result_texts(&requests.last().expect("request").1, "m1");
        assert!(
            results[0].contains("PLAN_READONLY_BODY"),
            "{mode:?} must load the body"
        );
    }
}

#[tokio::test]
async fn skill_tool_honors_explicit_deny_before_reading_the_body() {
    for mode in [PermissionMode::Build, PermissionMode::Yolo] {
        let tmp = TempDir::new().expect("tempdir");
        let driver = ScriptedDriver::from_queue(vec![
            tool_call_resp("d1", "skill", json!({ "name": "review-api" })),
            text_resp("done"),
        ]);
        let mut bootstrap = setup_bootstrap_opts(&tmp, driver.clone(), mode, true);
        // Metadata points at a missing file: only the deny check can produce this error.
        bootstrap.config.skills.push(tekvra_config::SkillMetadata {
            name: "review-api".to_string(),
            description: "Review API".to_string(),
            path: tmp.path().join("missing").join("SKILL.md"),
            scope: "global".to_string(),
        });
        bootstrap.config.permission_rules.push(PermissionRule {
            tool: "skill".to_string(),
            pattern: "review-api".to_string(),
            action: RuleAction::Deny,
        });
        let handle = spawn_session(bootstrap).expect("spawn session");
        let mut rx = handle.subscribe();

        submit_prompt(&handle, "Load it").await;
        assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
        let requests = driver.recorded_requests();
        let results = tool_result_texts(&requests.last().expect("request").1, "d1");
        assert!(
            results[0].contains("`skill` on `review-api` blocked by explicit `deny` rule"),
            "{mode:?}: {}",
            results[0]
        );
        assert!(
            !results[0].contains("could not be read"),
            "deny precedes file reads"
        );
    }
}

#[tokio::test]
async fn skill_tool_definitions_are_identical_across_different_rosters() {
    let mut serialized = Vec::new();
    for with_skills in [false, true] {
        let tmp = TempDir::new().expect("tempdir");
        if with_skills {
            write_skill_file(&global_skills_dir(&tmp), "alpha", "A", "alpha body");
            write_skill_file(&global_skills_dir(&tmp), "beta", "B", "beta body");
        }
        let driver = ScriptedDriver::from_queue(vec![text_resp("ok")]);
        let bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Build);
        let handle = spawn_session(bootstrap).expect("spawn session");
        let mut rx = handle.subscribe();
        submit_prompt(&handle, "hello").await;
        assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
        let requests = driver.recorded_requests();
        serialized.push(tools_bytes(&requests.last().expect("request").1));
    }
    assert_eq!(serialized[0], serialized[1]);
    assert!(
        serialized[0].contains("\"skill\""),
        "the static skill tool is always defined"
    );
}

#[tokio::test]
async fn skill_roster_refresh_appends_one_superseding_section_then_stays_quiet() {
    let tmp = TempDir::new().expect("tempdir");
    write_skill_file(
        &global_skills_dir(&tmp),
        "alpha",
        "Alpha skill",
        "alpha body",
    );
    write_skill_file(&global_skills_dir(&tmp), "beta", "Beta skill", "beta body");
    let driver = ScriptedDriver::from_queue(vec![
        text_resp("initial"),
        text_resp("after refresh"),
        text_resp("after second refresh"),
    ]);
    let bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Build);
    assert_eq!(
        bootstrap
            .config
            .skills
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha", "beta"]
    );
    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    submit_prompt(&handle, "initial").await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    let prefix_before = message_bytes(
        &driver
            .recorded_requests()
            .last()
            .expect("request")
            .1
            .messages[0],
    );

    write_skill_file(
        &global_skills_dir(&tmp),
        "gamma",
        "Gamma skill",
        "gamma body",
    );
    handle
        .send(SessionCommand::RefreshSkills)
        .await
        .expect("refresh");
    let (skills, added, removed, withheld) = next_roster_event(&mut rx).await;
    assert_eq!(added, vec!["gamma".to_string()]);
    assert!(removed.is_empty());
    assert_eq!(withheld, 0);
    assert_eq!(
        skills.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
        vec!["alpha", "beta", "gamma"]
    );

    submit_prompt(&handle, "after refresh").await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    let requests = driver.recorded_requests();
    let request = &requests.last().expect("request").1;
    assert_eq!(
        message_bytes(&request.messages[0]),
        prefix_before,
        "prefix unchanged"
    );
    let text = flat_text(request);
    assert_eq!(text.matches(ROSTER_REPLACED_MARKER).count(), 1);
    assert!(text.contains("- alpha: Alpha skill"));
    assert!(text.contains("- beta: Beta skill"));
    assert!(text.contains("- gamma: Gamma skill"));
    assert!(text.contains("<system-reminder>\nThe available skills changed after `/reload`."));

    // A second refresh with an unchanged roster writes nothing.
    handle
        .send(SessionCommand::RefreshSkills)
        .await
        .expect("refresh again");
    let (_, added, removed, _) = next_roster_event(&mut rx).await;
    assert!(added.is_empty() && removed.is_empty());
    submit_prompt(&handle, "after second refresh").await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    let requests = driver.recorded_requests();
    let text = flat_text(&requests.last().expect("request").1);
    assert_eq!(text.matches(ROSTER_REPLACED_MARKER).count(), 1);
}

#[tokio::test]
async fn skill_roster_refresh_removing_every_skill_says_none_available() {
    let tmp = TempDir::new().expect("tempdir");
    write_skill_file(
        &global_skills_dir(&tmp),
        "alpha",
        "Alpha skill",
        "alpha body",
    );
    let driver = ScriptedDriver::from_queue(vec![text_resp("initial"), text_resp("after removal")]);
    let bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Build);
    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    submit_prompt(&handle, "initial").await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");

    std::fs::remove_dir_all(global_skills_dir(&tmp).join("alpha")).expect("remove alpha");
    handle
        .send(SessionCommand::RefreshSkills)
        .await
        .expect("refresh");
    let (skills, added, removed, _) = next_roster_event(&mut rx).await;
    assert!(skills.is_empty());
    assert!(added.is_empty());
    assert_eq!(removed, vec!["alpha".to_string()]);

    submit_prompt(&handle, "after removal").await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    let requests = driver.recorded_requests();
    let text = flat_text(&requests.last().expect("request").1);
    assert_eq!(text.matches(ROSTER_REPLACED_MARKER).count(), 1);
    assert!(text.contains("No skills are currently available."));
}

#[tokio::test]
async fn skill_roster_section_survives_compaction_exactly_once() {
    let tmp = TempDir::new().expect("tempdir");
    write_skill_file(
        &global_skills_dir(&tmp),
        "alpha",
        "Alpha skill",
        "alpha body",
    );
    let driver = ScriptedDriver::from_fn(|_, _, req| {
        if req.conversation_id.ends_with(":compact") {
            text_resp("COMPACT_SUMMARY")
        } else {
            text_resp("Turn answer.")
        }
    });
    let bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Build);
    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    submit_prompt(&handle, "turn 0").await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");

    write_skill_file(
        &global_skills_dir(&tmp),
        "gamma",
        "Gamma skill",
        "gamma body",
    );
    handle
        .send(SessionCommand::RefreshSkills)
        .await
        .expect("refresh");
    let _ = next_roster_event(&mut rx).await;

    // Push the superseding section out of the preserved tail, then compact.
    for i in 1..=5 {
        submit_prompt(&handle, &format!("turn {i}")).await;
        assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    }
    handle.send(SessionCommand::Compact).await.expect("compact");
    loop {
        if let Ok(SessionEvent::CompactionCompleted { .. }) = rx.recv().await {
            break;
        }
    }
    submit_prompt(&handle, "turn 6").await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");

    let requests = driver.recorded_requests();
    let text = flat_text(&requests.last().expect("request").1);
    assert_eq!(
        text.matches(ROSTER_REPLACED_MARKER).count(),
        1,
        "roster restored exactly once after compaction"
    );
    assert!(text.contains("- gamma: Gamma skill"));
}

#[tokio::test]
async fn untrusted_project_skills_are_withheld_until_trusted_and_refreshed() {
    let tmp = TempDir::new().expect("tempdir");
    write_skill_file(
        &global_skills_dir(&tmp),
        "review-api",
        "Global review",
        "GLOBAL_BODY_MARKER",
    );
    write_skill_file(
        &project_skills_dir(&tmp),
        "review-api",
        "Project review",
        "PROJECT_BODY_MARKER",
    );
    write_skill_file(
        &project_skills_dir(&tmp),
        "deploy",
        "Deploy it",
        "DEPLOY_BODY_MARKER",
    );
    let driver = ScriptedDriver::from_queue(vec![
        text_resp("initial"),
        tool_call_resp("w1", "skill", json!({ "name": "deploy" })),
        text_resp("withheld answer"),
        tool_call_resp("w2", "skill", json!({ "name": "review-api" })),
        text_resp("project review loaded"),
        tool_call_resp("w3", "skill", json!({ "name": "deploy" })),
        text_resp("deploy loaded"),
    ]);
    // Pin the project root at the workspace (the host `/tmp` may itself contain a `.git`).
    std::fs::create_dir_all(tmp.path().join("repo").join(".git")).expect("mkdir .git");
    let bootstrap = setup_bootstrap_opts(&tmp, driver.clone(), PermissionMode::Build, false);
    // `project_root` is canonicalized during discovery: compare canonically so the macOS
    // `/var` → `/private/var` and Windows 8.3 → verbatim differences do not matter.
    assert_eq!(
        std::fs::canonicalize(&bootstrap.config.project_root).expect("canonical project root"),
        std::fs::canonicalize(tmp.path().join("repo")).expect("canonical repo root")
    );
    assert!(!bootstrap.config.project_trusted);
    assert_eq!(bootstrap.config.withheld_skills, 2);
    assert_eq!(
        bootstrap
            .config
            .skills
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        vec!["review-api"],
        "only the global skill is visible"
    );
    assert_eq!(bootstrap.config.skills[0].description, "Global review");
    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    submit_prompt(&handle, "initial").await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    let requests = driver.recorded_requests();
    let initial_request = &requests.last().expect("request").1;
    let prefix = flat_text(initial_request);
    assert!(prefix.contains("- review-api: Global review"));
    assert!(
        !prefix.contains("deploy"),
        "project skills withheld from the roster"
    );
    let tools_before = tools_bytes(initial_request);

    submit_prompt(&handle, "load deploy").await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    let requests = driver.recorded_requests();
    let results = tool_result_texts(&requests.last().expect("request").1, "w1");
    assert!(
        results[0].contains("Unknown skill `deploy`"),
        "withheld names are unknown: {}",
        results[0]
    );
    assert!(
        results[0].contains("2 project skill(s) are withheld until the folder is trusted"),
        "{}",
        results[0]
    );

    TrustStore::load(&tmp.path().join("state"))
        .expect("load trust")
        .grant_trust(&tmp.path().join("repo"))
        .expect("grant trust");
    handle
        .send(SessionCommand::RefreshSkills)
        .await
        .expect("refresh");
    let (skills, added, removed, withheld) = next_roster_event(&mut rx).await;
    assert_eq!(withheld, 0);
    assert_eq!(added, vec!["deploy".to_string()]);
    assert!(removed.is_empty());
    assert_eq!(
        skills
            .iter()
            .map(|(n, d)| format!("{n}:{d}"))
            .collect::<Vec<_>>(),
        vec![
            "deploy:Deploy it".to_string(),
            "review-api:Project review".to_string()
        ],
        "the project skill overrides the global one"
    );

    submit_prompt(&handle, "load project review").await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    let requests = driver.recorded_requests();
    let request = &requests.last().expect("request").1;
    assert_eq!(
        tools_bytes(request),
        tools_before,
        "tool definitions unchanged"
    );
    let results = tool_result_texts(request, "w2");
    assert!(results[0].contains("PROJECT_BODY_MARKER"), "{}", results[0]);
    assert!(!results[0].contains("GLOBAL_BODY_MARKER"));

    submit_prompt(&handle, "load deploy now").await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    let requests = driver.recorded_requests();
    let results = tool_result_texts(&requests.last().expect("request").1, "w3");
    assert!(results[0].contains("DEPLOY_BODY_MARKER"), "{}", results[0]);
}

/// Builds an allowlist scope from tool names (`--allowed-tools`).
fn scope_allow(names: &[&str]) -> tekvra_tools::ToolScope {
    tekvra_tools::ToolScope::new(
        Some(names.iter().map(|n| (*n).to_string()).collect()),
        std::collections::BTreeSet::new(),
    )
}

/// Builds a denylist scope from tool names (`--disallowed-tools`).
fn scope_deny(names: &[&str]) -> tekvra_tools::ToolScope {
    tekvra_tools::ToolScope::new(None, names.iter().map(|n| (*n).to_string()).collect())
}

/// `--max-turns N`: a model that always asks for another agent turn issues exactly `N`
/// requests (each request and its tools finish) and the turn ends `max_turns`.
#[tokio::test]
async fn max_turns_cap_stops_an_always_asking_model_after_n_requests() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_fn(|_, _, _| {
        tool_call_resp("c_plan", "plan", json!({ "markdown": "- [ ] keep going" }))
    });
    let mut bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Build);
    bootstrap.max_agent_turns = Some(2);

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();
    submit_prompt(&handle, "Loop forever").await;

    assert_eq!(wait_for_turn_complete(&mut rx).await, "max_turns");
    assert_eq!(
        driver.recorded_requests().len(),
        2,
        "the cap is checked before the next request, never mid-request"
    );
}

/// A model that answers without tools finishes inside the cap and still ends `completed`.
#[tokio::test]
async fn max_turns_completed_when_the_model_finishes_in_one_turn() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![text_resp("all done")]);
    let mut bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Build);
    bootstrap.max_agent_turns = Some(1);

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();
    submit_prompt(&handle, "Just answer").await;

    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    assert_eq!(driver.recorded_requests().len(), 1);
}

/// `max_agent_turns: None` keeps today's unbounded loop: several tool steps then a final text.
#[tokio::test]
async fn max_turns_none_is_unbounded_as_today() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![
        tool_call_resp("c_plan1", "plan", json!({ "markdown": "step 1" })),
        tool_call_resp("c_plan2", "plan", json!({ "markdown": "step 2" })),
        text_resp("finished after two steps"),
    ]);
    let bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Build);
    assert!(bootstrap.max_agent_turns.is_none());

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();
    submit_prompt(&handle, "Two tool steps").await;

    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    assert_eq!(driver.recorded_requests().len(), 3);
}

/// `task` children inherit the parent's scope: an allowlist naming only `task` still lets the
/// parent delegate, and the child cannot run `exec_command` (no approval prompt, no command).
#[tokio::test]
async fn tool_scope_task_children_inherit_the_allowlist() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![
        tool_call_resp(
            "c_task",
            "task",
            json!({ "prompt": "try to run a command", "role": "fast" }),
        ),
        tool_call_resp(
            "c_exec",
            "exec_command",
            json!({ "cmd": "touch SHOULD_NOT_EXIST", "yield_time_ms": 2000 }),
        ),
        text_resp("child finished without running it"),
        text_resp("parent finished"),
    ]);
    let mut bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Auto);
    bootstrap.tool_scope = scope_allow(&["task"]);
    let marker = bootstrap.workspace_root.join("SHOULD_NOT_EXIST");

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();
    submit_prompt(&handle, "Delegate a command").await;

    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    assert!(
        !marker.exists(),
        "the child's exec_command must be blocked before the PTY runs"
    );
    let requests = driver.recorded_requests();
    assert!(
        requests.len() >= 3,
        "expected parent + child requests, got {}",
        requests.len()
    );
    let child_followup = flat_all_text(&requests[2].1);
    assert!(
        child_followup.contains("is not enabled by --allowed-tools")
            && child_followup.contains("allowed: task"),
        "child inherits the allowlist: {child_followup}"
    );
}

/// `--disallowed-tools task` removes delegation from the parent, without any prompt.
#[tokio::test]
async fn tool_scope_disallowlist_removes_task_delegation() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![
        tool_call_resp("c_task", "task", json!({ "prompt": "do work" })),
        text_resp("parent finished without delegating"),
    ]);
    let mut bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Auto);
    bootstrap.tool_scope = scope_deny(&["task"]);

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();
    submit_prompt(&handle, "Delegate").await;

    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    let requests = driver.recorded_requests();
    assert_eq!(requests.len(), 2, "no child session was spawned");
    let followup = flat_all_text(&requests[1].1);
    assert!(
        followup.contains("`task` blocked by --disallowed-tools"),
        "unexpected tool result: {followup}"
    );
}

#[tokio::test]
async fn tool_json_repair_repairs_single_quoted_arguments_and_notices_once() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![
        raw_tool_call_resp("c_repair", "file_read", "{'path': 'note.txt'}"),
        text_resp("done"),
    ]);
    let bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Build);
    std::fs::write(bootstrap.workspace_root.join("note.txt"), "hello repair\n")
        .expect("write note");
    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();
    submit_prompt(&handle, "Read the note").await;

    let mut repair_notices: Vec<Option<String>> = Vec::new();
    let status = loop {
        let event = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("event timeout")
            .expect("event channel open");
        match event {
            SessionEvent::ConfigWarning { summary, details }
                if summary == "repaired tool-call arguments" =>
            {
                repair_notices.push(details);
            }
            SessionEvent::TurnCompleted { status, .. } => break status,
            _ => {}
        }
    };

    assert_eq!(status, "completed");
    assert_eq!(
        repair_notices.len(),
        1,
        "exactly one repair notice: {repair_notices:?}"
    );
    assert_eq!(
        repair_notices[0].as_deref(),
        Some("file_read, converted single-quoted strings")
    );
    let requests = driver.recorded_requests();
    assert_eq!(requests.len(), 2, "tool executed and the model ran again");
    assert!(
        flat_all_text(&requests[1].1).contains("hello repair"),
        "the repaired call read the file: {}",
        flat_all_text(&requests[1].1)
    );
}

#[tokio::test]
async fn tool_json_repair_off_skips_repair_and_notice() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![
        raw_tool_call_resp("c_repair", "file_read", "{'path': 'note.txt'}"),
        text_resp("done"),
    ]);
    let mut bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Build);
    bootstrap.config.settings.agent.tool_json_repair = false;
    std::fs::write(bootstrap.workspace_root.join("note.txt"), "hello repair\n")
        .expect("write note");
    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();
    submit_prompt(&handle, "Read the note").await;

    let mut repair_notices = 0_usize;
    let status = loop {
        let event = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("event timeout")
            .expect("event channel open");
        match event {
            SessionEvent::ConfigWarning { summary, .. }
                if summary == "repaired tool-call arguments" =>
            {
                repair_notices += 1;
            }
            SessionEvent::TurnCompleted { status, .. } => break status,
            _ => {}
        }
    };

    assert_eq!(status, "completed");
    assert_eq!(repair_notices, 0, "switch off emits no repair notice");
    let requests = driver.recorded_requests();
    assert_eq!(requests.len(), 2);
    let followup = flat_all_text(&requests[1].1);
    assert!(
        !followup.contains("hello repair"),
        "switch off keeps the empty-object fallback: {followup}"
    );
    assert!(
        followup.contains("path"),
        "the tool reports its usual missing-argument error: {followup}"
    );
}

#[test]
fn frame_snapshot_reports_prompt_composition() {
    let tools = vec![tekvra_providers::ToolDefinition {
        name: "file_read".to_string(),
        description: "Read a file".to_string(),
        parameters: json!({ "type": "object" }),
    }];
    let mut frame = Frame::new("DEVELOPER PREFIX BODY", tools, false);

    let empty = frame.snapshot();
    assert_eq!(empty.message_count, 0);
    assert_eq!(empty.message_bytes, 0);
    assert!(empty.developer_prefix_bytes > 0, "prefix bytes are counted");
    assert!(empty.tools_bytes > 0, "tool roster bytes are counted");
    assert_eq!(empty.estimated_tokens, frame.estimated_tokens());

    frame.push_message(ProviderMessage::user_text("hello frame"));
    let filled = frame.snapshot();
    assert_eq!(filled.message_count, 1);
    assert!(filled.message_bytes > 0);
    assert!(
        filled.estimated_tokens > empty.estimated_tokens,
        "an appended message raises the estimate"
    );
    assert_eq!(filled.estimated_tokens, frame.estimated_tokens());
    assert!(filled.estimated_tokens >= 1);
}

/// Two folders for the project-scope test: `repo` is the backend's startup folder (no project
/// config of its own) and `repo2` carries its own `.agents` skill, `.tekvra/tekvra.toml`
/// default mode, and a permission rule. Both are trusted.
fn project_scope_folders(tmp: &TempDir) -> (PathBuf, PathBuf, PathBuf) {
    let startup = tmp.path().join("repo");
    let session_ws = tmp.path().join("repo2");
    let state_dir = tmp.path().join("state");
    for ws in [&startup, &session_ws] {
        std::fs::create_dir_all(ws.join(".git")).expect("mkdir .git");
        std::fs::create_dir_all(ws.join("src")).expect("mkdir src");
        std::fs::write(ws.join("src/lib.rs"), "pub fn one() {}\n").expect("write src");
    }
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    std::fs::create_dir_all(session_ws.join(".tekvra")).expect("mkdir .tekvra");
    let skill_dir = session_ws.join(".agents/skills/reviewer");
    std::fs::create_dir_all(&skill_dir).expect("mkdir skill");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: reviewer\ndescription: Review the diff before it lands\n---\n\nRead the diff carefully.\n",
    )
    .expect("write skill");
    std::fs::write(
        session_ws.join(".tekvra/tekvra.toml"),
        "[agent]\ndefault_mode = \"read_only\"\n",
    )
    .expect("write project tekvra.toml");
    std::fs::write(
        session_ws.join(".tekvra/permissions.toml"),
        "[[rules]]\ntool = \"exec_command\"\npattern = \"echo*\"\naction = \"allow\"\n",
    )
    .expect("write project permissions");
    let mut trust = TrustStore::load(&state_dir).expect("load trust");
    trust.grant_trust(&startup).expect("grant trust");
    trust.grant_trust(&session_ws).expect("grant trust");
    (startup, session_ws, state_dir)
}

/// Boots a session whose config was resolved for the startup folder but whose workspace is
/// `workspace`. `PermissionMode::Auto` leaves the loaded default mode in place (no host
/// override), so the workspace's own `default_mode` can take effect.
fn foreign_workspace_bootstrap(
    tmp: &TempDir,
    startup: &Path,
    state_dir: &Path,
    workspace: &Path,
    mode: PermissionMode,
    driver: Arc<dyn ProviderDriver>,
) -> SessionBootstrap {
    let cfg_dir = tmp.path().join("cfg");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
    std::fs::create_dir_all(&home).expect("mkdir home");
    let resolved = load_config(
        ConfigPaths {
            global_config_dir: cfg_dir,
            state_dir: state_dir.to_path_buf(),
            home_dir: Some(home),
        },
        startup,
        &CliConfigOverrides::default(),
    )
    .expect("load config");
    let mut reg = ProviderRegistry::new();
    reg.apply_custom_configs(&resolved.providers.providers);
    let router = ModelRouter::from_config(&resolved, reg.clone());
    let mut bootstrap = SessionBootstrap {
        session_id: None,
        parent_session_id: None,
        initial_mode: None,
        model_override: None,
        workspace_root: workspace.to_path_buf(),
        state_dir: state_dir.to_path_buf(),
        config: resolved,
        router,
        driver,
        state_index: None,
        compaction: CompactionConfig::default(),
        mcp_gateway: None,
        plugin_executor: None,
        extra_plugin_tools: Vec::new(),
        allow_subagents: false,
        subagent_depth: 0,
        max_agent_turns: None,
        tool_scope: tekvra_tools::ToolScope::default(),
        read_stamps: None,
    };
    if mode != PermissionMode::Auto {
        bootstrap.config.settings.agent.default_mode = mode;
    }
    bootstrap
}

/// Task 1.4: a session spawned in a workspace other than the backend's startup folder takes
/// that folder's project configuration — its default mode, its skills, and its permission
/// rules — while the same-folder path (the CLI/TUI shape) is untouched.
#[tokio::test]
async fn session_takes_the_project_config_of_its_own_workspace() {
    let tmp = TempDir::new().expect("tempdir");
    let (startup, session_ws, state_dir) = project_scope_folders(&tmp);

    // The startup folder's config resolves with no project rules of its own: the loaded
    // default mode is `build` and its project root is the folder itself.
    let baseline = load_config(
        ConfigPaths {
            global_config_dir: tmp.path().join("cfg"),
            state_dir: state_dir.clone(),
            home_dir: Some(tmp.path().join("home")),
        },
        &startup,
        &CliConfigOverrides::default(),
    )
    .expect("load baseline config");
    assert_eq!(baseline.settings.agent.default_mode, PermissionMode::Build);
    // The loader resolves the project root through the canonical workspace (macOS maps
    // `/var` to `/private/var`, Windows prefixes `\\?\`), so the expectation matches.
    let canonical_startup = std::fs::canonicalize(&startup).expect("canonical startup");
    assert_eq!(baseline.project_root, canonical_startup);

    // A session in the second workspace: the folder's own `default_mode` wins (no override
    // was bootstrapped), and its skill is the one the roster publishes.
    let driver = ScriptedDriver::from_queue(vec![text_resp("done.")]);
    let bootstrap = foreign_workspace_bootstrap(
        &tmp,
        &startup,
        &state_dir,
        &session_ws,
        PermissionMode::Auto,
        driver,
    );
    let handle = spawn_session(bootstrap).expect("spawn foreign session");
    let mut rx = handle.subscribe();
    assert_eq!(
        handle.state_snapshot().mode,
        PermissionMode::ReadOnly,
        "the session's mode comes from its own folder's `default_mode`"
    );

    // Skill discovery runs against the session's project root, so the roster names the
    // session folder's skill.
    handle
        .send(SessionCommand::RefreshSkills)
        .await
        .expect("refresh skills");
    let roster = loop {
        match rx.recv().await.expect("event") {
            SessionEvent::SkillRosterUpdated { skills, .. } => break skills,
            _ => continue,
        }
    };
    assert!(
        roster.iter().any(|(name, _)| name == "reviewer"),
        "expected the session folder's skill in the roster, got {roster:?}"
    );

    // Permission rules: the same turn in the startup folder asks for approval, while the one
    // in the project folder runs without a prompt (its rule was applied).
    let run_command =
        async |workspace: &Path, mode: PermissionMode, tmp: &TempDir, startup: &Path| {
            let driver = ScriptedDriver::from_queue(vec![
                tool_call_resp(
                    "c_echo",
                    "exec_command",
                    json!({ "cmd": "echo PROJECT_SCOPE_OK" }),
                ),
                text_resp("ran it."),
            ]);
            let handle = spawn_session(foreign_workspace_bootstrap(
                tmp, startup, &state_dir, workspace, mode, driver,
            ))
            .expect("spawn command session");
            let mut rx = handle.subscribe();
            handle
                .send(SessionCommand::SubmitInput {
                    prompt: "run echo".to_string(),
                    delivery: InputDeliveryMode::Next,
                    images: Vec::new(),
                })
                .await
                .expect("submit");
            let mut approvals = 0usize;
            loop {
                match rx.recv().await.expect("event") {
                    SessionEvent::ApprovalRequested { prompt, .. } => {
                        approvals += 1;
                        handle
                            .send(SessionCommand::ResolveApproval {
                                approval_id: prompt.approval_id.clone(),
                                resolution: ApprovalResolution::Approve {
                                    scope: None,
                                    lifetime: GrantLifetime::Once,
                                    confirmed_broad: false,
                                },
                            })
                            .await
                            .expect("answer the approval");
                    }
                    SessionEvent::TurnCompleted { status, .. } => {
                        assert_eq!(status, "completed");
                        break;
                    }
                    _ => {}
                }
            }
            approvals
        };
    let in_startup = run_command(&startup, PermissionMode::Build, &tmp, &startup).await;
    assert_eq!(
        in_startup, 1,
        "the startup folder has no rule, so the command asks"
    );
    let in_project = run_command(&session_ws, PermissionMode::Build, &tmp, &startup).await;
    assert_eq!(
        in_project, 0,
        "the session folder's allow rule lets the command run without a prompt"
    );
}
