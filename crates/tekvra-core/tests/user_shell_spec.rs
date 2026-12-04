//! Specification tests for the `!` user shell (`phase9-tui-inspectors-custom-commands` 6.4):
//! authorization through the `exec_command` ladder, streaming, cancellation, the 64 KiB cap,
//! and the guarantee that nothing reaches the frame, the rollout, or the next model request.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tekvra_config::{CliConfigOverrides, ConfigPaths, PermissionRule, TrustStore, load_config};
#[cfg(unix)]
use tekvra_core::session::{USER_SHELL_OUTPUT_CAP_BYTES, USER_SHELL_TRUNCATED_LINE};
use tekvra_core::{CompactionConfig, SessionBootstrap, SessionHandle, spawn_session};
use tekvra_protocol::{
    ApprovalPrompt, ApprovalResolution, ApprovalScope, GrantLifetime, InputDeliveryMode,
    PermissionMode, RuleAction, SessionCommand, SessionEvent, TokenUsage,
};
use tekvra_providers::{
    CompletionRequest, CompletionResponse, MessagePart, MessageRole, ModelCapabilities,
    ModelRouter, ProviderDefinition, ProviderDriver, ProviderError, ProviderMessage,
    ProviderRegistry, StreamDelta,
};
use tempfile::TempDir;
use tokio::sync::broadcast;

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
            input_tokens: 10,
            cached_input_tokens: 0,
            output_tokens: 5,
            reasoning_tokens: 0,
            cost_usd: 0.0,
        },
        served_by_account: "mock".to_string(),
    }
}

fn setup_bootstrap(
    tmp: &TempDir,
    driver: Arc<dyn ProviderDriver>,
    mode: PermissionMode,
) -> SessionBootstrap {
    let ws = tmp.path().join("repo");
    let home = tmp.path().join("home");
    let cfg_dir = tmp.path().join("cfg");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir ws");
    std::fs::create_dir_all(&home).expect("mkdir home");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");

    let mut trust = TrustStore::load(&state_dir).expect("load trust");
    trust.grant_trust(&ws).expect("grant trust");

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

fn allow_rule(tool: &str, pattern: &str) -> PermissionRule {
    PermissionRule {
        tool: tool.to_string(),
        pattern: pattern.to_string(),
        action: RuleAction::Allow,
    }
}

fn deny_rule(tool: &str, pattern: &str) -> PermissionRule {
    PermissionRule {
        tool: tool.to_string(),
        pattern: pattern.to_string(),
        action: RuleAction::Deny,
    }
}

/// A completed `!` run as seen by a host: announced id, merged output, status, warnings.
struct ShellRun {
    shell_id: String,
    output: String,
    exit_code: Option<i32>,
    status: String,
    warnings: Vec<String>,
    approvals: Vec<ApprovalPrompt>,
}

async fn next_event(rx: &mut broadcast::Receiver<SessionEvent>) -> SessionEvent {
    loop {
        match rx.recv().await {
            Ok(event) => return event,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => panic!("session event channel closed"),
        }
    }
}

/// Sends `!command` and collects its events until `ShellCompleted`, approving any prompt once
/// with an exact-command scope (the interactive host's "run once" answer).
async fn run_shell(
    handle: &SessionHandle,
    rx: &mut broadcast::Receiver<SessionEvent>,
    cmd: &str,
) -> ShellRun {
    handle
        .send(SessionCommand::RunShell {
            command_line: cmd.to_string(),
        })
        .await
        .expect("send RunShell");
    let mut shell_id: Option<String> = None;
    let mut output = String::new();
    let mut warnings = Vec::new();
    let mut approvals = Vec::new();
    loop {
        match next_event(rx).await {
            SessionEvent::ShellOutput {
                shell_id: id,
                chunk,
            } => {
                shell_id.get_or_insert(id);
                output.push_str(&chunk);
            }
            SessionEvent::ShellCompleted {
                shell_id: id,
                exit_code,
                status,
            } => {
                let shell_id = shell_id.unwrap_or(id);
                return ShellRun {
                    shell_id,
                    output,
                    exit_code,
                    status,
                    warnings,
                    approvals,
                };
            }
            SessionEvent::ConfigWarning { summary, .. } => warnings.push(summary),
            SessionEvent::ApprovalRequested { prompt, .. } => {
                let resolution = ApprovalResolution::Approve {
                    scope: Some(ApprovalScope::ExactCommand {
                        command: cmd.to_string(),
                    }),
                    lifetime: GrantLifetime::Once,
                    confirmed_broad: false,
                };
                let approval_id = prompt.approval_id.clone();
                approvals.push(prompt);
                handle
                    .send(SessionCommand::ResolveApproval {
                        approval_id,
                        resolution,
                    })
                    .await
                    .expect("resolve approval");
            }
            _ => {}
        }
    }
}

fn flatten_request_text(request: &CompletionRequest) -> String {
    let mut text = String::new();
    for message in &request.messages {
        for part in &message.parts {
            match part {
                MessagePart::Text { text: t, .. } => {
                    text.push_str(t);
                    text.push('\n');
                }
                MessagePart::ToolCall {
                    name,
                    arguments_json,
                    ..
                } => {
                    text.push_str(name);
                    text.push_str(arguments_json);
                    text.push('\n');
                }
                MessagePart::ToolResult { output, .. } => {
                    text.push_str(output);
                    text.push('\n');
                }
                MessagePart::Reasoning { summary, .. } => {
                    text.push_str(&summary.join(" "));
                    text.push('\n');
                }
                MessagePart::Image { source_path, .. } => {
                    text.push_str(source_path.as_deref().unwrap_or("<inline>"));
                    text.push('\n');
                }
            }
        }
    }
    text
}

/// Bounded wait so a hung shell fails the test instead of the suite.
async fn with_timeout<F: Future>(label: &str, fut: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(20), fut)
        .await
        .unwrap_or_else(|_| panic!("timed out: {label}"))
}

#[tokio::test]
async fn user_shell_allow_rule_runs_and_exits_zero() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![text_resp("ok")]);
    let mut bootstrap = setup_bootstrap(&tmp, driver, PermissionMode::Build);
    bootstrap
        .config
        .permission_rules
        .push(allow_rule("exec_command", "touch*"));

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    let run = with_timeout(
        "allow rule run",
        run_shell(&handle, &mut rx, "touch allow-marker.txt"),
    )
    .await;

    assert_eq!(run.status, "completed", "{:?}", run.warnings);
    assert_eq!(run.exit_code, Some(0));
    assert!(run.approvals.is_empty(), "an allow rule must not prompt");
    assert!(
        tmp.path().join("repo").join("allow-marker.txt").is_file(),
        "the command ran in the workspace"
    );
}

#[tokio::test]
async fn user_shell_deny_rule_wins_in_yolo() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![text_resp("ok")]);
    let mut bootstrap = setup_bootstrap(&tmp, driver, PermissionMode::Yolo);
    bootstrap
        .config
        .permission_rules
        .push(deny_rule("exec_command", "touch*"));

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    let run = with_timeout(
        "denied run",
        run_shell(&handle, &mut rx, "touch denied-marker.txt"),
    )
    .await;

    assert_eq!(run.status, "failed");
    assert_eq!(run.exit_code, None);
    assert!(
        run.warnings
            .iter()
            .any(|w| w.contains("blocked by explicit `deny` rule")),
        "deny reason must reach the host: {:?}",
        run.warnings
    );
    assert!(
        !tmp.path().join("repo").join("denied-marker.txt").exists(),
        "a denied command must never spawn"
    );
}

#[tokio::test]
async fn user_shell_build_prompts_once_then_runs() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![text_resp("ok")]);
    let bootstrap = setup_bootstrap(&tmp, driver, PermissionMode::Build);

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    let run = with_timeout(
        "build prompt run",
        run_shell(&handle, &mut rx, "touch prompted-marker.txt"),
    )
    .await;

    assert_eq!(run.approvals.len(), 1, "Build prompts exactly once");
    let prompt = &run.approvals[0];
    assert_eq!(prompt.tool_name, "exec_command");
    assert_eq!(
        prompt.item_id, run.shell_id,
        "prompt correlates with the shell"
    );
    assert!(!prompt.once_only);
    assert_eq!(run.status, "completed");
    assert!(
        tmp.path()
            .join("repo")
            .join("prompted-marker.txt")
            .is_file(),
        "the approved command ran"
    );
}

// POSIX commands (`uname`, `eval`, `yes|head`) and their decomposition are Unix-specific.
#[cfg(unix)]
#[tokio::test]
async fn user_shell_dynamic_command_confirms_once_per_run() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![text_resp("ok")]);
    let bootstrap = setup_bootstrap(&tmp, driver, PermissionMode::Auto);

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    let first = with_timeout(
        "dynamic run 1",
        run_shell(&handle, &mut rx, "eval 'touch dyn-marker.txt'"),
    )
    .await;
    assert_eq!(
        first.approvals.len(),
        1,
        "Auto still confirms a dynamic command"
    );
    assert!(
        first.approvals[0].once_only,
        "dynamic commands are once-only"
    );
    assert_eq!(first.status, "completed");

    let second = with_timeout(
        "dynamic run 2",
        run_shell(&handle, &mut rx, "eval 'touch dyn-marker.txt'"),
    )
    .await;
    assert_eq!(
        second.approvals.len(),
        1,
        "a once-only confirmation is not remembered"
    );
    assert_eq!(second.status, "completed");
}

// POSIX commands (`uname`, `eval`, `yes|head`) and their decomposition are Unix-specific.
#[cfg(unix)]
#[tokio::test]
async fn user_shell_plan_mode_refuses_non_readonly() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![text_resp("ok")]);
    let mut bootstrap = setup_bootstrap(&tmp, driver, PermissionMode::Plan);
    bootstrap
        .config
        .permission_rules
        .push(allow_rule("exec_command", "touch*"));

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    let refused = with_timeout(
        "plan refusal",
        run_shell(&handle, &mut rx, "touch plan-refused.txt"),
    )
    .await;
    assert_eq!(refused.status, "failed");
    assert!(
        refused
            .warnings
            .iter()
            .any(|w| w.contains("blocked in `Plan` mode")),
        "Plan refusal must explain the mode: {:?}",
        refused.warnings
    );
    assert!(
        refused.approvals.is_empty(),
        "Plan refuses without prompting"
    );
    assert!(!tmp.path().join("repo").join("plan-refused.txt").exists());

    // Read-only commands stay available in `Plan`.
    let readonly = with_timeout("plan readonly", run_shell(&handle, &mut rx, "uname -s")).await;
    assert_eq!(readonly.status, "completed", "{:?}", readonly.warnings);
    assert!(!readonly.output.trim().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_shell_busy_session_refuses() {
    let tmp = TempDir::new().expect("tempdir");
    // The turn stays open on the main model call until the test releases it.
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let driver = ScriptedDriver::from_fn(move |_, _, _| {
        let _ = release_rx.lock().expect("lock").recv();
        text_resp("turn finished")
    });
    let bootstrap = setup_bootstrap(&tmp, driver, PermissionMode::Yolo);

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    handle
        .send(SessionCommand::SubmitInput {
            prompt: "hold the turn open".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit");
    loop {
        if let SessionEvent::TurnStarted { .. } = next_event(&mut rx).await {
            break;
        }
    }

    let run = with_timeout(
        "busy refusal",
        run_shell(&handle, &mut rx, "touch busy-marker.txt"),
    )
    .await;
    assert_eq!(run.status, "failed");
    assert!(
        run.warnings
            .iter()
            .any(|w| w.contains("interrupt the turn first")),
        "busy refusal text: {:?}",
        run.warnings
    );
    assert!(!tmp.path().join("repo").join("busy-marker.txt").exists());

    drop(release_tx);
    loop {
        if let SessionEvent::TurnCompleted { .. } = next_event(&mut rx).await {
            break;
        }
    }
    assert!(
        handle
            .state_snapshot()
            .last_frame_snapshot
            .is_some_and(|snapshot| snapshot.message_count >= 2),
        "the turn itself completed normally"
    );
}

#[tokio::test]
async fn user_shell_cancel_kills_the_child() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![text_resp("ok")]);
    let bootstrap = setup_bootstrap(&tmp, driver, PermissionMode::Yolo);

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    handle
        .send(SessionCommand::RunShell {
            command_line: "sleep 30".to_string(),
        })
        .await
        .expect("send RunShell");

    let started = std::time::Instant::now();
    let shell_id = loop {
        if let SessionEvent::ShellOutput { shell_id, .. } = next_event(&mut rx).await {
            break shell_id;
        }
    };
    handle
        .send(SessionCommand::CancelShell {
            shell_id: shell_id.clone(),
        })
        .await
        .expect("cancel");

    let (exit_code, status) = with_timeout("cancel completion", async {
        loop {
            if let SessionEvent::ShellCompleted {
                shell_id: id,
                exit_code,
                status,
            } = next_event(&mut rx).await
            {
                assert_eq!(id, shell_id);
                return (exit_code, status);
            }
        }
    })
    .await;
    assert_eq!(status, "cancelled");
    assert_eq!(exit_code, None);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "CancelShell must kill the child, not wait for it"
    );
}

// POSIX commands (`uname`, `eval`, `yes|head`) and their decomposition are Unix-specific.
#[cfg(unix)]
#[tokio::test]
async fn user_shell_truncates_output_at_the_cap() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![text_resp("ok")]);
    let bootstrap = setup_bootstrap(&tmp, driver, PermissionMode::Yolo);

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    let run = with_timeout(
        "truncating run",
        run_shell(&handle, &mut rx, "yes TRUNCATE_LINE | head -c 400000"),
    )
    .await;

    assert_eq!(run.status, "completed");
    assert_eq!(run.exit_code, Some(0));
    assert_eq!(
        run.output.matches(USER_SHELL_TRUNCATED_LINE).count(),
        1,
        "exactly one truncation marker"
    );
    assert!(
        run.output.len() <= USER_SHELL_OUTPUT_CAP_BYTES + USER_SHELL_TRUNCATED_LINE.len() + 2,
        "emitted {} bytes exceeds the {} byte cap",
        run.output.len(),
        USER_SHELL_OUTPUT_CAP_BYTES
    );
    assert!(
        run.output.len() >= USER_SHELL_OUTPUT_CAP_BYTES,
        "the cap is filled before truncating ({} bytes)",
        run.output.len()
    );
}

#[tokio::test]
async fn user_shell_output_never_reaches_the_frame_or_rollout() {
    const MARKER: &str = "MODEL_INVISIBLE_SHELL_TEXT";
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![text_resp("next request")]);
    let bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Yolo);

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();
    let before = handle
        .state_snapshot()
        .last_frame_snapshot
        .expect("snapshot");

    let run = with_timeout(
        "marker run",
        run_shell(&handle, &mut rx, &format!("printf {MARKER}")),
    )
    .await;
    assert_eq!(run.status, "completed", "{:?}", run.warnings);
    assert!(run.output.contains(MARKER));

    let after = handle
        .state_snapshot()
        .last_frame_snapshot
        .expect("snapshot");
    assert_eq!(
        after.message_count, before.message_count,
        "a `!` command appends nothing to the frame"
    );
    assert_eq!(after.message_bytes, before.message_bytes);
    assert_eq!(after.estimated_tokens, before.estimated_tokens);

    let rollout = std::fs::read_to_string(tekvra_storage::rollout_path(
        &tmp.path().join("state"),
        handle.session_id(),
    ))
    .expect("read rollout");
    assert!(
        !rollout.contains(MARKER),
        "shell output must never be persisted to the rollout"
    );

    handle
        .send(SessionCommand::SubmitInput {
            prompt: "next".to_string(),
            delivery: InputDeliveryMode::Next,
            images: Vec::new(),
        })
        .await
        .expect("submit");
    loop {
        if let SessionEvent::TurnCompleted { .. } = next_event(&mut rx).await {
            break;
        }
    }
    let requests = driver.recorded_requests();
    let text = flatten_request_text(&requests.last().expect("request").1);
    assert!(
        !text.contains(MARKER),
        "the next model request must contain no shell text"
    );
}

#[tokio::test]
async fn user_shell_rejects_a_second_concurrent_command() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![text_resp("ok")]);
    let bootstrap = setup_bootstrap(&tmp, driver, PermissionMode::Yolo);

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    handle
        .send(SessionCommand::RunShell {
            command_line: "sleep 30".to_string(),
        })
        .await
        .expect("send RunShell");
    let shell_id = loop {
        if let SessionEvent::ShellOutput { shell_id, .. } = next_event(&mut rx).await {
            break shell_id;
        }
    };

    let second = with_timeout(
        "second run",
        run_shell(&handle, &mut rx, "printf SECOND_SHELL"),
    )
    .await;
    assert_eq!(second.status, "failed");
    assert!(
        second
            .warnings
            .iter()
            .any(|w| w.contains("already running")),
        "second shell refusal: {:?}",
        second.warnings
    );
    assert!(!second.output.contains("SECOND_SHELL"));

    handle
        .send(SessionCommand::CancelShell { shell_id })
        .await
        .expect("cancel");
    loop {
        if let SessionEvent::ShellCompleted { .. } = next_event(&mut rx).await {
            break;
        }
    }
}
