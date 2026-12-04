//! Specification tests for the session message queue (`phase9-tui-message-queue` Task 3.4).
//!
//! Each test keeps a turn open with a slow, permission-allowed `exec_command`, queues prompts
//! through the router, and observes the runner's drain / hold behaviour through `SessionEvent`s.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use tekvra_config::{CliConfigOverrides, ConfigPaths, PermissionRule, TrustStore, load_config};
use tekvra_core::{CompactionConfig, SessionBootstrap, SessionHandle, spawn_session};
use tekvra_protocol::{
    InputDeliveryMode, InputImage, PermissionMode, QUEUE_MAX_ITEM_BYTES, QUEUE_MAX_ITEMS,
    QueueChange, QueueEdit, QueuedPrompt, RuleAction, SessionCommand, SessionEvent, TokenUsage,
};
use tekvra_providers::{
    CompletionRequest, CompletionResponse, MessagePart, MessageRole, ModelCapabilities,
    ModelRouter, ProviderDefinition, ProviderDriver, ProviderError, ProviderMessage,
    ProviderRegistry, StreamDelta,
};
use tekvra_storage::StateIndex;
use tempfile::TempDir;
use tokio::sync::broadcast;

struct ScriptedDriver {
    requests: Mutex<Vec<CompletionRequest>>,
    script: Mutex<VecDeque<CompletionResponse>>,
}

impl ScriptedDriver {
    fn from_queue(items: Vec<CompletionResponse>) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            script: Mutex::new(items.into()),
        })
    }

    fn recorded_requests(&self) -> Vec<CompletionRequest> {
        self.requests.lock().expect("lock").clone()
    }
}

#[async_trait]
impl ProviderDriver for ScriptedDriver {
    async fn complete(
        &self,
        _provider: &ProviderDefinition,
        _model: &ModelCapabilities,
        request: &CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.requests.lock().expect("lock").push(request.clone());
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

fn expensive_resp(text: &str) -> CompletionResponse {
    let mut response = text_resp(text);
    response.usage.cost_usd = 0.10;
    response
}

fn tool_call_resp(call_id: &str, name: &str, args: serde_json::Value) -> CompletionResponse {
    CompletionResponse {
        assistant_message: ProviderMessage {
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

/// A turn-opening tool call: the PTY keeps the turn busy long enough to queue prompts.
const SLOW_CALL_ID: &str = "c_slow";

fn slow_exec_resp() -> CompletionResponse {
    tool_call_resp(
        SLOW_CALL_ID,
        "exec_command",
        json!({
            "cmd": "sleep 1.0 && echo SLOW_TOOL_DONE",
            "yield_time_ms": 5000
        }),
    )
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

/// Lets the slow PTY command run without a permission prompt in `Build` mode.
fn allow_slow_exec(bootstrap: &mut SessionBootstrap) {
    for pattern in ["sleep*", "echo*"] {
        bootstrap.config.permission_rules.push(PermissionRule {
            tool: "exec_command".to_string(),
            pattern: pattern.to_string(),
            action: RuleAction::Allow,
        });
    }
}

fn spawn(tmp: &TempDir, driver: Arc<ScriptedDriver>, mode: PermissionMode) -> SessionHandle {
    let mut bootstrap = setup_bootstrap(tmp, driver, mode);
    allow_slow_exec(&mut bootstrap);
    spawn_session(bootstrap).expect("spawn session")
}

async fn submit(handle: &SessionHandle, prompt: &str, delivery: InputDeliveryMode) {
    handle
        .send(SessionCommand::SubmitInput {
            prompt: prompt.to_string(),
            delivery,
            images: Vec::new(),
        })
        .await
        .expect("submit");
}

async fn submit_with_images(handle: &SessionHandle, prompt: &str, images: Vec<InputImage>) {
    handle
        .send(SessionCommand::SubmitInput {
            prompt: prompt.to_string(),
            delivery: InputDeliveryMode::Next,
            images,
        })
        .await
        .expect("submit with images");
}

async fn edit(handle: &SessionHandle, edit: QueueEdit) {
    handle
        .send(SessionCommand::EditQueue { edit })
        .await
        .expect("edit queue");
}

async fn wait_for_turn_complete(rx: &mut broadcast::Receiver<SessionEvent>) -> String {
    loop {
        if let SessionEvent::TurnCompleted { status, .. } = rx.recv().await.expect("event") {
            return status;
        }
    }
}

async fn wait_for_item_started(rx: &mut broadcast::Receiver<SessionEvent>, item_id: &str) {
    loop {
        match rx.recv().await.expect("event") {
            SessionEvent::ItemStarted {
                kind, item_id: got, ..
            } if kind == "tool_call" && got == item_id => {
                return;
            }
            SessionEvent::TurnCompleted { status, .. } => {
                panic!("turn ended (`{status}`) before tool `{item_id}` started")
            }
            _ => {}
        }
    }
}

async fn next_queue_update(
    rx: &mut broadcast::Receiver<SessionEvent>,
) -> (Vec<QueuedPrompt>, QueueChange) {
    loop {
        if let SessionEvent::QueueUpdated { items, change, .. } = rx.recv().await.expect("event") {
            return (items, change);
        }
    }
}

async fn wait_for_queue_len(
    rx: &mut broadcast::Receiver<SessionEvent>,
    len: usize,
) -> Vec<QueuedPrompt> {
    loop {
        let (items, _) = next_queue_update(rx).await;
        if items.len() == len {
            return items;
        }
    }
}

async fn wait_for_warning(rx: &mut broadcast::Receiver<SessionEvent>) -> String {
    loop {
        if let SessionEvent::ConfigWarning { summary, .. } = rx.recv().await.expect("event") {
            return summary;
        }
    }
}

/// Asserts no turn starts before `window` elapses (ignoring unrelated events).
async fn assert_no_turn_starts(rx: &mut broadcast::Receiver<SessionEvent>, window: Duration) {
    let observed = tokio::time::timeout(window, async {
        loop {
            match rx.recv().await {
                Ok(SessionEvent::TurnStarted { .. }) => return,
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    })
    .await;
    assert!(observed.is_err(), "a turn started unexpectedly");
}

fn last_user_text(request: &CompletionRequest) -> String {
    request
        .messages
        .iter()
        .rev()
        .find(|message| message.role == MessageRole::User)
        .map(|message| {
            message
                .parts
                .iter()
                .filter_map(|part| match part {
                    MessagePart::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn request_has_image(request: &CompletionRequest) -> bool {
    request
        .messages
        .iter()
        .flat_map(|message| &message.parts)
        .any(|part| matches!(part, MessagePart::Image { .. }))
}

fn queued_texts(items: &[QueuedPrompt]) -> Vec<String> {
    items.iter().map(|item| item.text.clone()).collect()
}

#[tokio::test]
async fn queued_prompts_drain_one_per_boundary_in_order() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![
        slow_exec_resp(),
        text_resp("turn one done"),
        text_resp("reply A"),
        text_resp("reply B"),
        text_resp("reply C"),
    ]);
    let handle = spawn(&tmp, Arc::clone(&driver), PermissionMode::Build);
    let mut rx = handle.subscribe();

    submit(&handle, "TURN_ONE", InputDeliveryMode::Next).await;
    wait_for_item_started(&mut rx, SLOW_CALL_ID).await;
    for text in ["ONLY_A", "ONLY_B", "ONLY_C"] {
        submit(&handle, text, InputDeliveryMode::Next).await;
    }
    let items = wait_for_queue_len(&mut rx, 3).await;
    assert_eq!(queued_texts(&items), vec!["ONLY_A", "ONLY_B", "ONLY_C"]);
    assert!(items.iter().all(|item| !item.held));

    let mut markers = Vec::new();
    let mut completed = 0;
    loop {
        match rx.recv().await.expect("event") {
            SessionEvent::QueueUpdated {
                change: QueueChange::Sent { text },
                ..
            } => markers.push(format!("sent:{text}")),
            SessionEvent::TurnStarted { .. } => markers.push("start".to_string()),
            SessionEvent::TurnCompleted { status, .. } => {
                assert_eq!(status, "completed");
                completed += 1;
                if completed == 4 {
                    break;
                }
            }
            _ => {}
        }
    }
    assert_eq!(
        markers,
        vec![
            "sent:ONLY_A",
            "start",
            "sent:ONLY_B",
            "start",
            "sent:ONLY_C",
            "start",
        ],
        "each drained prompt is announced before its turn starts and starts exactly one turn"
    );
    assert!(handle.queue().is_empty(), "queue drains empty");

    let requests = driver.recorded_requests();
    let users: Vec<String> = requests.iter().map(last_user_text).collect();
    assert_eq!(
        &users[users.len() - 3..],
        &[
            "ONLY_A".to_string(),
            "ONLY_B".to_string(),
            "ONLY_C".to_string()
        ],
        "one new user prompt per drained turn, in order"
    );
}

#[tokio::test]
async fn edit_before_the_boundary_changes_the_prompt_that_runs() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![
        slow_exec_resp(),
        text_resp("turn one done"),
        text_resp("edited A done"),
    ]);
    let handle = spawn(&tmp, Arc::clone(&driver), PermissionMode::Build);
    let mut rx = handle.subscribe();

    submit(&handle, "TURN_ONE", InputDeliveryMode::Next).await;
    wait_for_item_started(&mut rx, SLOW_CALL_ID).await;
    submit(&handle, "ORIGINAL_A", InputDeliveryMode::Next).await;
    let items = wait_for_queue_len(&mut rx, 1).await;
    assert_eq!(
        items[0].mode,
        PermissionMode::Build,
        "the mode current when the prompt is queued is captured"
    );
    let id = items[0].id.clone();

    edit(
        &handle,
        QueueEdit::Edit {
            id,
            text: "EDITED_A".to_string(),
        },
    )
    .await;
    let (items, change) = next_queue_update(&mut rx).await;
    assert_eq!(change, QueueChange::Changed);
    assert_eq!(queued_texts(&items), vec!["EDITED_A"]);

    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");
    assert!(handle.queue().is_empty());

    let requests = driver.recorded_requests();
    let last = last_user_text(requests.last().expect("request"));
    assert_eq!(last, "EDITED_A", "only the edited text runs");
    let all_text: String = requests
        .iter()
        .map(last_user_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!all_text.contains("ORIGINAL_A"));
}

#[tokio::test]
async fn interrupt_holds_the_queue_until_release_runs_it_in_order() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![
        slow_exec_resp(),
        text_resp("turn one done"),
        text_resp("reply A"),
        text_resp("reply B"),
    ]);
    let handle = spawn(&tmp, Arc::clone(&driver), PermissionMode::Build);
    let mut rx = handle.subscribe();

    submit(&handle, "TURN_ONE", InputDeliveryMode::Next).await;
    wait_for_item_started(&mut rx, SLOW_CALL_ID).await;
    submit(&handle, "A_PROMPT", InputDeliveryMode::Next).await;
    submit(&handle, "B_PROMPT", InputDeliveryMode::Next).await;
    let queued = wait_for_queue_len(&mut rx, 2).await;
    assert_eq!(queued_texts(&queued), vec!["A_PROMPT", "B_PROMPT"]);

    handle
        .send(SessionCommand::InterruptTurn)
        .await
        .expect("interrupt");

    let mut interrupted = false;
    let mut held_items = None;
    loop {
        match rx.recv().await.expect("event") {
            SessionEvent::TurnCompleted { status, .. } => {
                assert_eq!(status, "interrupted");
                interrupted = true;
            }
            SessionEvent::QueueUpdated {
                change: QueueChange::Held,
                items,
                ..
            } => held_items = Some(items),
            _ => {}
        }
        if interrupted && held_items.is_some() {
            break;
        }
    }
    let held = held_items.expect("Held event");
    assert_eq!(queued_texts(&held), vec!["A_PROMPT", "B_PROMPT"]);
    assert!(held.iter().all(|item| item.held));
    let snapshot = handle.queue();
    assert_eq!(queued_texts(&snapshot), vec!["A_PROMPT", "B_PROMPT"]);
    assert!(snapshot.iter().all(|item| item.held));

    assert_no_turn_starts(&mut rx, Duration::from_millis(250)).await;

    edit(&handle, QueueEdit::ReleaseHeld).await;
    let mut markers = Vec::new();
    let mut completed = 0;
    loop {
        match rx.recv().await.expect("event") {
            SessionEvent::QueueUpdated {
                change: QueueChange::Sent { text },
                ..
            } => markers.push(format!("sent:{text}")),
            SessionEvent::TurnStarted { .. } => markers.push("start".to_string()),
            SessionEvent::TurnCompleted { status, .. } => {
                assert_eq!(status, "completed");
                completed += 1;
                if completed == 2 {
                    break;
                }
            }
            _ => {}
        }
    }
    assert_eq!(
        markers,
        vec!["sent:A_PROMPT", "start", "sent:B_PROMPT", "start"]
    );
    assert!(handle.queue().is_empty());

    let requests = driver.recorded_requests();
    let users: Vec<String> = requests.iter().map(last_user_text).collect();
    let a_at = users
        .iter()
        .position(|u| u == "A_PROMPT")
        .expect("A request");
    let b_at = users
        .iter()
        .position(|u| u == "B_PROMPT")
        .expect("B request");
    assert!(a_at < b_at, "released prompts run in queue order");
}

#[tokio::test]
async fn replace_preempts_but_does_not_hold_the_queue() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![
        slow_exec_resp(),
        text_resp("turn one done"),
        text_resp("replacement done"),
        text_resp("queued A done"),
    ]);
    let handle = spawn(&tmp, Arc::clone(&driver), PermissionMode::Build);
    let mut rx = handle.subscribe();

    submit(&handle, "TURN_ONE", InputDeliveryMode::Next).await;
    wait_for_item_started(&mut rx, SLOW_CALL_ID).await;
    submit(&handle, "QUEUED_A", InputDeliveryMode::Next).await;
    wait_for_queue_len(&mut rx, 1).await;
    submit(&handle, "REPLACEMENT", InputDeliveryMode::Replace).await;

    let mut markers = Vec::new();
    let mut statuses = Vec::new();
    loop {
        match rx.recv().await.expect("event") {
            SessionEvent::TurnStarted { .. } => markers.push("start".to_string()),
            SessionEvent::QueueUpdated {
                change: QueueChange::Sent { text },
                ..
            } => markers.push(format!("sent:{text}")),
            SessionEvent::QueueUpdated {
                change: QueueChange::Held,
                ..
            } => panic!("Replace must not hold the queue"),
            SessionEvent::TurnCompleted { status, .. } => {
                statuses.push(status);
                if statuses.len() == 3 {
                    break;
                }
            }
            _ => {}
        }
    }
    assert_eq!(statuses, vec!["interrupted", "completed", "completed"]);
    assert_eq!(
        markers,
        vec!["start", "sent:QUEUED_A", "start"],
        "the replacement runs first, then the queued prompt"
    );
    assert!(handle.queue().is_empty());

    let requests = driver.recorded_requests();
    let users: Vec<String> = requests.iter().map(last_user_text).collect();
    let replacement_at = users
        .iter()
        .position(|u| u == "REPLACEMENT")
        .expect("replacement request");
    let queued_at = users
        .iter()
        .position(|u| u == "QUEUED_A")
        .expect("queued request");
    assert!(replacement_at < queued_at);
}

#[tokio::test]
async fn bounded_refusals_leave_the_snapshot_unchanged_and_idle_images_are_accepted() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![
        slow_exec_resp(),
        text_resp("turn one done"),
        text_resp("image turn done"),
    ]);
    let handle = spawn(&tmp, Arc::clone(&driver), PermissionMode::Build);
    let mut rx = handle.subscribe();

    submit(&handle, "TURN_ONE", InputDeliveryMode::Next).await;
    wait_for_item_started(&mut rx, SLOW_CALL_ID).await;
    for index in 0..QUEUE_MAX_ITEMS {
        submit(&handle, &format!("queued {index}"), InputDeliveryMode::Next).await;
    }
    let full = wait_for_queue_len(&mut rx, QUEUE_MAX_ITEMS).await;
    assert_eq!(full.len(), QUEUE_MAX_ITEMS);

    submit(&handle, "one too many", InputDeliveryMode::Next).await;
    let warning = wait_for_warning(&mut rx).await;
    assert!(warning.contains("queue"), "full warning: {warning}");
    assert_eq!(handle.queue().len(), QUEUE_MAX_ITEMS);

    let oversized = "x".repeat(QUEUE_MAX_ITEM_BYTES + 1);
    submit(&handle, &oversized, InputDeliveryMode::Next).await;
    let warning = wait_for_warning(&mut rx).await;
    assert!(
        warning.contains("bytes"),
        "oversize warning names the bound: {warning}"
    );
    assert_eq!(handle.queue().len(), QUEUE_MAX_ITEMS);

    submit_with_images(
        &handle,
        "queued image",
        vec![InputImage {
            media_type: "image/png".to_string(),
            data_base64: "AAAA".to_string(),
            source_path: None,
        }],
    )
    .await;
    let warning = wait_for_warning(&mut rx).await;
    assert!(
        warning.contains("image"),
        "queued images are refused: {warning}"
    );
    assert_eq!(handle.queue().len(), QUEUE_MAX_ITEMS);

    handle
        .send(SessionCommand::InterruptTurn)
        .await
        .expect("interrupt");
    loop {
        if let SessionEvent::TurnCompleted { status, .. } = rx.recv().await.expect("event") {
            assert_eq!(status, "interrupted");
            break;
        }
    }
    assert_eq!(handle.queue().len(), QUEUE_MAX_ITEMS);
    assert!(handle.queue().iter().all(|item| item.held));

    // Idle submissions still take the direct path and accept images.
    submit_with_images(
        &handle,
        "IDLE_IMAGE_PROMPT",
        vec![InputImage {
            media_type: "image/png".to_string(),
            data_base64: "AAAA".to_string(),
            source_path: None,
        }],
    )
    .await;
    assert_eq!(wait_for_turn_complete(&mut rx).await, "completed");

    let requests = driver.recorded_requests();
    let last = requests.last().expect("image request");
    assert_eq!(last_user_text(last), "IDLE_IMAGE_PROMPT");
    assert!(
        request_has_image(last),
        "idle image submissions keep their attachments"
    );
    assert_eq!(
        handle.queue().len(),
        QUEUE_MAX_ITEMS,
        "an idle direct turn never drains a fully held queue"
    );
}

#[tokio::test]
async fn reopened_session_restores_held_prompts_and_send_now_runs_only_one() {
    let tmp = TempDir::new().expect("tempdir");
    let session_id = "thr_queue_resume".to_string();
    let old_driver = ScriptedDriver::from_queue(vec![slow_exec_resp(), text_resp("old turn done")]);
    let mut bootstrap = setup_bootstrap(&tmp, old_driver, PermissionMode::Build);
    allow_slow_exec(&mut bootstrap);
    bootstrap.session_id = Some(session_id.clone());
    // Run the old session on its own runtime and stop mid-turn: dropping the runtime is the
    // in-process equivalent of `tekvra resume` after the process died while the turn ran.
    let queued_ids = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("old session runtime");
        runtime.block_on(async move {
            let handle = spawn_session(bootstrap).expect("spawn old session");
            let mut rx = handle.subscribe();
            submit(&handle, "TURN_ONE", InputDeliveryMode::Next).await;
            wait_for_item_started(&mut rx, SLOW_CALL_ID).await;
            submit(&handle, "RESTORED_A", InputDeliveryMode::Next).await;
            submit(&handle, "RESTORED_B", InputDeliveryMode::Next).await;
            wait_for_queue_len(&mut rx, 2)
                .await
                .into_iter()
                .map(|item| item.id)
                .collect::<Vec<_>>()
        })
    })
    .join()
    .expect("old session thread");
    let lease = tmp
        .path()
        .join("state")
        .join("leases")
        .join(format!("{session_id}.lock"));
    let _ = std::fs::remove_file(lease);

    let new_driver = ScriptedDriver::from_queue(vec![text_resp("sent now done")]);
    let mut bootstrap = setup_bootstrap(&tmp, new_driver.clone(), PermissionMode::Build);
    allow_slow_exec(&mut bootstrap);
    bootstrap.session_id = Some(session_id);
    let reopened = spawn_session(bootstrap).expect("reopen session");
    let mut rx = reopened.subscribe();

    let restored = reopened.queue();
    assert_eq!(queued_texts(&restored), vec!["RESTORED_A", "RESTORED_B"]);
    assert_eq!(
        restored
            .iter()
            .map(|item| item.id.clone())
            .collect::<Vec<_>>(),
        queued_ids,
        "restored ids are stable"
    );
    assert!(
        restored.iter().all(|item| item.held),
        "restored prompts are held"
    );
    assert_no_turn_starts(&mut rx, Duration::from_millis(250)).await;

    edit(
        &reopened,
        QueueEdit::SendNow {
            id: queued_ids[0].clone(),
        },
    )
    .await;
    let mut sent_text = None;
    loop {
        match rx.recv().await.expect("event") {
            SessionEvent::QueueUpdated {
                change: QueueChange::Sent { text },
                ..
            } => sent_text = Some(text),
            SessionEvent::TurnCompleted { status, .. } => {
                assert_eq!(status, "completed");
                break;
            }
            _ => {}
        }
    }
    assert_eq!(sent_text.as_deref(), Some("RESTORED_A"));
    let remaining = reopened.queue();
    assert_eq!(queued_texts(&remaining), vec!["RESTORED_B"]);
    assert!(remaining[0].held);
    assert_eq!(
        new_driver.recorded_requests().len(),
        1,
        "SendNow runs only the selected prompt"
    );
}

#[tokio::test]
async fn edits_moves_holds_and_send_now_publish_expected_snapshots() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![
        slow_exec_resp(),
        text_resp("turn one done"),
        text_resp("B done"),
    ]);
    let handle = spawn(&tmp, Arc::clone(&driver), PermissionMode::Build);
    let mut rx = handle.subscribe();

    submit(&handle, "TURN_ONE", InputDeliveryMode::Next).await;
    wait_for_item_started(&mut rx, SLOW_CALL_ID).await;
    submit(&handle, "A_PROMPT", InputDeliveryMode::Next).await;
    submit(&handle, "B_PROMPT", InputDeliveryMode::Next).await;
    submit(&handle, "C_PROMPT", InputDeliveryMode::Next).await;
    let items = wait_for_queue_len(&mut rx, 3).await;
    let ids: Vec<String> = items.iter().map(|item| item.id.clone()).collect();

    edit(
        &handle,
        QueueEdit::Move {
            id: ids[2].clone(),
            position: 0,
        },
    )
    .await;
    let (items, change) = next_queue_update(&mut rx).await;
    assert_eq!(change, QueueChange::Changed);
    assert_eq!(
        queued_texts(&items),
        vec!["C_PROMPT", "A_PROMPT", "B_PROMPT"]
    );

    edit(&handle, QueueEdit::Remove { id: ids[0].clone() }).await;
    let (items, _) = next_queue_update(&mut rx).await;
    assert_eq!(queued_texts(&items), vec!["C_PROMPT", "B_PROMPT"]);

    edit(
        &handle,
        QueueEdit::SetHeld {
            id: ids[1].clone(),
            held: true,
        },
    )
    .await;
    let (items, _) = next_queue_update(&mut rx).await;
    assert!(items.iter().find(|item| item.id == ids[1]).expect("B").held);

    edit(
        &handle,
        QueueEdit::SetHeld {
            id: ids[1].clone(),
            held: false,
        },
    )
    .await;
    let (items, _) = next_queue_update(&mut rx).await;
    assert!(!items.iter().find(|item| item.id == ids[1]).expect("B").held);

    edit(
        &handle,
        QueueEdit::SetHeld {
            id: ids[1].clone(),
            held: true,
        },
    )
    .await;
    let _ = next_queue_update(&mut rx).await;

    edit(&handle, QueueEdit::SendNow { id: ids[1].clone() }).await;
    let (items, _) = next_queue_update(&mut rx).await;
    assert_eq!(queued_texts(&items), vec!["B_PROMPT", "C_PROMPT"]);
    assert!(
        !items[0].held,
        "running SendNow clears held and moves the prompt to the front"
    );

    edit(
        &handle,
        QueueEdit::Remove {
            id: "q_stale".to_string(),
        },
    )
    .await;
    let warning = wait_for_warning(&mut rx).await;
    assert!(
        warning.contains("q_stale"),
        "stale id warning names the prompt: {warning}"
    );
    assert_eq!(
        queued_texts(&handle.queue()),
        vec!["B_PROMPT", "C_PROMPT"],
        "a stale id changes nothing"
    );

    handle
        .send(SessionCommand::InterruptTurn)
        .await
        .expect("interrupt");
    loop {
        if let SessionEvent::TurnCompleted { status, .. } = rx.recv().await.expect("event") {
            assert_eq!(status, "interrupted");
            break;
        }
    }
    assert!(handle.queue().iter().all(|item| item.held));

    edit(&handle, QueueEdit::SendNow { id: ids[1].clone() }).await;
    let mut sent_text = None;
    loop {
        match rx.recv().await.expect("event") {
            SessionEvent::QueueUpdated {
                change: QueueChange::Sent { text },
                ..
            } => sent_text = Some(text),
            SessionEvent::TurnCompleted { status, .. } => {
                assert_eq!(status, "completed");
                break;
            }
            _ => {}
        }
    }
    assert_eq!(sent_text.as_deref(), Some("B_PROMPT"));
    let remaining = handle.queue();
    assert_eq!(queued_texts(&remaining), vec!["C_PROMPT"]);
    assert!(remaining[0].held);
    assert_eq!(
        last_user_text(driver.recorded_requests().last().expect("request")),
        "B_PROMPT"
    );
}

#[tokio::test]
async fn refused_drained_prompt_returns_to_the_front_held_and_nothing_else_drains() {
    let tmp = TempDir::new().expect("tempdir");
    let driver = ScriptedDriver::from_queue(vec![slow_exec_resp(), expensive_resp("expensive")]);
    let mut bootstrap = setup_bootstrap(&tmp, driver.clone(), PermissionMode::Build);
    allow_slow_exec(&mut bootstrap);
    bootstrap.session_id = Some("thr_queue_cap".to_string());
    bootstrap.state_index = Some(Arc::new(Mutex::new(
        StateIndex::open(&bootstrap.state_dir).expect("open index"),
    )));
    bootstrap
        .state_index
        .as_ref()
        .expect("index")
        .lock()
        .expect("lock")
        .record_usage(
            "thr_queue_cap",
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
        .expect("seed usage");
    bootstrap.config.settings.agent.spend_limit_usd = Some(0.40);

    let handle = spawn_session(bootstrap).expect("spawn session");
    let mut rx = handle.subscribe();

    submit(&handle, "TURN_ONE", InputDeliveryMode::Next).await;
    wait_for_item_started(&mut rx, SLOW_CALL_ID).await;
    submit(&handle, "CAP_A", InputDeliveryMode::Next).await;
    submit(&handle, "CAP_B", InputDeliveryMode::Next).await;
    wait_for_queue_len(&mut rx, 2).await;

    let mut refused = false;
    let mut held_items = None;
    loop {
        match rx.recv().await.expect("event") {
            SessionEvent::TurnRefused { .. } => refused = true,
            SessionEvent::QueueUpdated {
                change: QueueChange::Held,
                items,
                ..
            } => held_items = Some(items),
            _ => {}
        }
        if refused && held_items.is_some() {
            break;
        }
    }
    let held = held_items.expect("Held event");
    assert_eq!(queued_texts(&held), vec!["CAP_A", "CAP_B"]);
    assert!(held.iter().all(|item| item.held));
    assert_eq!(queued_texts(&handle.queue()), vec!["CAP_A", "CAP_B"]);
    assert!(handle.queue().iter().all(|item| item.held));

    assert_no_turn_starts(&mut rx, Duration::from_millis(300)).await;
    assert_eq!(
        driver.recorded_requests().len(),
        2,
        "the refused prompt never reaches the provider"
    );
    assert_eq!(
        handle.queue().len(),
        2,
        "nothing else drains after the refusal"
    );
}
