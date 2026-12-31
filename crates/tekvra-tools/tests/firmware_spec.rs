//! Integration tests for the `firmware_flash` / `firmware_test` registry
//! tools: permission gates, spend cap, and dry-run behaviour. No hardware
//! is involved; dry-run and gate tests stop before any PTY execution.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tekvra_config::{AgentSettings, PermissionRule, SpendWindow};
use tekvra_protocol::{PermissionMode, TokenUsage, ToolOutput};
use tekvra_providers::ModelCapabilities;
use tekvra_storage::{StateIndex, WorkspaceSnapshotStore};
use tekvra_tools::{
    MontyCodeSandbox, NativeToolRegistry, PermissionEvaluator, PtySessionManager, ReadStamps,
    SafeWebFetcher, ToolExecutionContext, WorkspacePathLocks, build_tool_definitions_for_model,
};
use tempfile::TempDir;

fn make_ctx(
    ws: PathBuf,
    state_dir: PathBuf,
    mode: PermissionMode,
    rules: Vec<PermissionRule>,
) -> ToolExecutionContext {
    let index = StateIndex::open(&state_dir).expect("open state index");
    let snapshots = WorkspaceSnapshotStore::new(&state_dir);
    let evaluator = PermissionEvaluator::new(
        mode,
        std::fs::canonicalize(&ws).expect("canon ws"),
        Some(ws.clone()),
        rules,
        Vec::new(),
    );
    ToolExecutionContext {
        session_id: "thr_firmware_01".to_string(),
        turn_id: "turn_01".to_string(),
        workspace_root: std::fs::canonicalize(&ws).expect("canon ws"),
        settings: AgentSettings::default(),
        path_locks: WorkspacePathLocks::new(),
        pty_manager: PtySessionManager::new(None),
        web_fetcher: SafeWebFetcher::new(&[]),
        code_sandbox: MontyCodeSandbox,
        permissions: Arc::new(Mutex::new(evaluator)),
        state_index: Some(Arc::new(Mutex::new(index))),
        snapshots: Some(snapshots),
        mcp_gateway: None,
        approval_cb: None,
        question_cb: None,
        lsp_manager: None,
        memory_store: None,
        plan_markdown: Arc::new(Mutex::new(String::new())),
        todos: Arc::new(Mutex::new(Vec::new())),
        tool_scope: tekvra_tools::ToolScope::default(),
        read_stamps: ReadStamps::default(),
        aimachip_proxy: None,
    }
}

fn text_of(output: &ToolOutput) -> String {
    match output {
        ToolOutput::Text { text } => text.clone(),
        other => panic!("expected Text output, got {other:?}"),
    }
}

fn parse_json(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("tool output is not JSON ({e}): {text}"))
}

fn write_firmware(ws: &std::path::Path) -> PathBuf {
    let path = ws.join("firmware.bin");
    std::fs::write(&path, b"fake firmware").expect("write firmware");
    path
}

#[test]
fn firmware_tools_are_in_the_tool_roster() {
    let caps = ModelCapabilities::resolve("openai", "gpt-5.4-codex", None);
    let defs = build_tool_definitions_for_model(&caps);
    let names: Vec<&str> = defs.iter().map(|def| def.name.as_str()).collect();
    assert!(names.contains(&"firmware_flash"), "roster: {names:?}");
    assert!(names.contains(&"firmware_test"), "roster: {names:?}");
}

#[tokio::test]
async fn firmware_flash_is_blocked_in_plan_mode() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir");
    let firmware = write_firmware(&ws);
    let ctx = make_ctx(ws, state, PermissionMode::Plan, Vec::new());
    let err = NativeToolRegistry::new()
        .execute(
            &ctx,
            "c_flash_plan",
            "firmware_flash",
            &json!({
                "driver": "esptool",
                "firmware_path": firmware.to_string_lossy(),
                "port": "COM3",
            }),
        )
        .await
        .expect_err("Plan mode must block flash");
    assert!(err.to_string().contains("permission denied"), "{err}");
}

#[tokio::test]
async fn firmware_flash_requires_approval_in_build_mode_without_a_callback() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir");
    let firmware = write_firmware(&ws);
    let ctx = make_ctx(ws, state, PermissionMode::Build, Vec::new());
    let err = NativeToolRegistry::new()
        .execute(
            &ctx,
            "c_flash_build",
            "firmware_flash",
            &json!({
                "driver": "esptool",
                "firmware_path": firmware.to_string_lossy(),
                "port": "COM3",
            }),
        )
        .await
        .expect_err("Build mode without an approval callback must deny flash");
    assert!(err.to_string().contains("approval required"), "{err}");
}

#[tokio::test]
async fn firmware_flash_dry_run_plans_in_plan_mode_without_running() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir");
    let firmware = write_firmware(&ws);
    let ctx = make_ctx(ws, state, PermissionMode::Plan, Vec::new());
    let out = NativeToolRegistry::new()
        .execute(
            &ctx,
            "c_flash_dry",
            "firmware_flash",
            &json!({
                "driver": "esptool",
                "firmware_path": firmware.to_string_lossy(),
                "port": "COM3",
                "dry_run": true,
            }),
        )
        .await
        .expect("dry run plans");
    let body = parse_json(&text_of(&out));
    assert_eq!(body["status"], "dry_run");
    assert_eq!(body["dry_run"], true);
    assert_eq!(body["argv"][0], "esptool.py");
    assert_eq!(body["argv"][5], "write-flash");
    assert_eq!(body["exit_code"], Value::Null);
}

#[tokio::test]
async fn firmware_flash_respects_the_spend_cap_before_any_command() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir");
    let firmware = write_firmware(&ws);
    let mut ctx = make_ctx(ws, state, PermissionMode::Auto, Vec::new());
    ctx.settings.spend_limit_usd = Some(0.5);
    ctx.settings.spend_limit_window = SpendWindow::Session;
    {
        let index = ctx
            .state_index
            .as_ref()
            .expect("state index")
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        index
            .record_usage(
                "thr_firmware_01",
                "turn_0",
                "model",
                &TokenUsage {
                    input_tokens: 1,
                    cached_input_tokens: 0,
                    output_tokens: 1,
                    reasoning_tokens: 0,
                    cost_usd: 1.0,
                },
                1_700_000_000,
            )
            .expect("record usage");
    }
    let out = NativeToolRegistry::new()
        .execute(
            &ctx,
            "c_flash_cap",
            "firmware_flash",
            &json!({
                "driver": "esptool",
                "firmware_path": firmware.to_string_lossy(),
                "port": "COM3",
            }),
        )
        .await
        .expect("spend cap returns a structured error document");
    let body = parse_json(&text_of(&out));
    assert_eq!(body["status"], "error");
    assert_eq!(body["error"]["kind"], "spend_cap_exceeded");
    assert_eq!(body["error"]["window"], "session");
}

#[tokio::test]
async fn firmware_flash_deny_rule_blocks_even_in_auto_mode() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir");
    let firmware = write_firmware(&ws);
    let rules = vec![PermissionRule {
        tool: "exec_command".to_string(),
        pattern: "esptool.py*".to_string(),
        action: tekvra_protocol::RuleAction::Deny,
    }];
    let ctx = make_ctx(ws, state, PermissionMode::Auto, rules);
    let err = NativeToolRegistry::new()
        .execute(
            &ctx,
            "c_flash_deny",
            "firmware_flash",
            &json!({
                "driver": "esptool",
                "firmware_path": firmware.to_string_lossy(),
                "port": "COM3",
            }),
        )
        .await
        .expect_err("deny rule must block flash in Auto mode");
    assert!(err.to_string().contains("deny"), "{err}");
}

#[tokio::test]
async fn firmware_test_dry_run_plans_the_probe() {
    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&ws).expect("mkdir");
    let ctx = make_ctx(ws, state, PermissionMode::Build, Vec::new());
    let out = NativeToolRegistry::new()
        .execute(
            &ctx,
            "c_test_dry",
            "firmware_test",
            &json!({
                "driver": "dfu-util",
                "dry_run": true,
            }),
        )
        .await
        .expect("dry run plans");
    let body = parse_json(&text_of(&out));
    assert_eq!(body["tool"], "firmware_test");
    assert_eq!(body["status"], "dry_run");
    assert_eq!(body["argv"], json!(["dfu-util", "-l"]));
}
